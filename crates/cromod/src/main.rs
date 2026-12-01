//! `cromod NAME`: record to the volume described by `/etc/cromo/NAME.toml`,
//! serving publishers on `/run/cromo/NAME.sock` (SPEC §11).
//!
//! SIGINT/SIGTERM: store what was received, commit, exit. SIGUSR1 (or
//! SIGPWR on Linux): power is failing; make everything received durable and
//! write nothing more (SPEC R6.7).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cromo::FileDev;
use cromod::{Config, Listener, Options};

static STOP: AtomicBool = AtomicBool::new(false);
static POWER_FAIL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_power_fail(_: libc::c_int) {
    POWER_FAIL.store(true, Ordering::SeqCst);
}

fn install_signals() {
    // SAFETY: the handlers only store to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, on_power_fail as *const () as libc::sighandler_t);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        libc::signal(libc::SIGPWR, on_power_fail as *const () as libc::sighandler_t);
    }
}

const USAGE: &str = "usage: cromod NAME | cromod --config FILE [--socket PATH]

NAME selects /etc/cromo/NAME.toml and /run/cromo/NAME.sock (run as the
systemd template unit cromod@NAME). The socket's group decides who may
connect; each track's `writers` decide who may publish it.";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let (mut config, mut socket, mut name) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" => config = Some(PathBuf::from(args.next().context(USAGE)?)),
            "--socket" => socket = Some(PathBuf::from(args.next().context(USAGE)?)),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            s if !s.starts_with('-') && name.is_none() => name = Some(s.to_string()),
            _ => bail!("{USAGE}"),
        }
    }
    let config = match (&config, &name) {
        (Some(c), None) => c.clone(),
        (None, Some(n)) => PathBuf::from(format!("/etc/cromo/{n}.toml")),
        _ => bail!("{USAGE}"),
    };
    let text = std::fs::read_to_string(&config).with_context(|| format!("reading {}", config.display()))?;
    let cfg = Config::parse(&text).with_context(|| format!("in {}", config.display()))?;
    let socket = match socket.or(cfg.socket.clone()) {
        Some(s) => s,
        None => PathBuf::from(format!("/run/cromo/{}.sock", name.as_deref().context("no socket path: give --socket")?)),
    };
    if cfg.members.is_empty() {
        bail!("{}: no member devices", config.display());
    }
    // Exclusive: a mounted card, or a second daemon, makes this fail. A
    // member that is absent is left out: the volume runs degraded (R2.14).
    let mut devs = Vec::new();
    for m in &cfg.members {
        match FileDev::open_exclusive(m) {
            Ok(d) => devs.push(d),
            Err(e) if cfg.members.len() > 1 && e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("cromod: member {} is absent: running degraded", m.display());
            }
            Err(e) => return Err(e).with_context(|| format!("opening {}", m.display())),
        }
    }
    let direct = devs.iter().all(|d| d.is_direct());
    let dev = cromo::MultiDev::open(devs)?;
    let member = &cfg.members[0];
    install_signals();
    let listener = Listener::bind(&socket, 0o660).with_context(|| format!("binding {}", socket.display()))?;
    let run = cromod::serve(&cfg, dev, listener, Options::default()).with_context(|| member.display().to_string())?;
    eprintln!(
        "cromod: recording to {}{} ({}), {} tracks, socket {}, commit every {} ms",
        member.display(),
        if cfg.members.len() > 1 { format!(" and {} more", cfg.members.len() - 1) } else { String::new() },
        if direct { "O_DIRECT" } else { "buffered" },
        cfg.tracks.len(),
        socket.display(),
        cfg.commit_ms
    );
    let mut failed = false;
    while !STOP.load(Ordering::SeqCst) {
        if POWER_FAIL.swap(false, Ordering::SeqCst) && !failed {
            failed = true;
            eprintln!("cromod: power-fail signal: storing what was received, then halting");
            run.power_fail();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let st = run.stats();
    run.stop()?;
    eprintln!(
        "cromod: stopped; {} connections, {} objects, publishers blocked {:.1} ms, {} commits",
        st.connections,
        st.appended,
        st.blocked_ns as f64 / 1e6,
        st.commits
    );
    Ok(())
}
