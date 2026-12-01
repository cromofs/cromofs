//! The origin's choice of source for a group (R13.7), and serving it.

use crate::Group;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Camera,
    Bucket,
}

/// What the origin knows when a group is asked for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Situation {
    /// The card still holds the group (from the camera's `index` track).
    pub on_camera: bool,
    /// Its segment is in the bucket.
    pub in_bucket: bool,
    pub camera_reachable: bool,
    /// The viewer is on the camera's network and can reach it directly.
    pub viewer_on_lan: bool,
    /// Share of the camera's uplink budget not in use (0 to 1), after live
    /// viewing and `cromo-sync`.
    pub uplink_free: f64,
    /// Cost of serving the group's bytes from each source, in the same unit
    /// (cloud egress price; what the camera's uplink is worth).
    pub egress_cost: f64,
    pub uplink_cost: f64,
}

/// Least free uplink at which the camera serves what the bucket also has.
pub const UPLINK_RESERVE: f64 = 0.25;

/// Which source serves the group; `None`: it is nowhere, and is reported
/// absent (the player falls back to another alternate).
///
/// Availability decides first. A viewer on the camera's network gets
/// everything the camera has from the camera. Otherwise what is in the
/// bucket comes from the bucket, which costs the camera nothing and works
/// with it offline, unless the camera is strictly cheaper and has uplink to
/// spare. What is only on the card (the live edge, HD not yet uploaded)
/// comes from the camera if it can be reached.
pub fn choose(s: &Situation) -> Option<Source> {
    let camera = s.on_camera && s.camera_reachable;
    match (camera, s.in_bucket) {
        (false, false) => None,
        (true, false) => Some(Source::Camera),
        (false, true) => Some(Source::Bucket),
        (true, true) if s.viewer_on_lan => Some(Source::Camera),
        (true, true) if s.uplink_cost < s.egress_cost && s.uplink_free >= UPLINK_RESERVE => Some(Source::Camera),
        (true, true) => Some(Source::Bucket),
    }
}

/// Something that can serve a group by ID: a [`crate::Track`] over the card
/// or over a view of the bucket.
pub trait Fetch {
    fn fetch(&self, id: u64) -> Option<Group>;
}

impl<D: cromo::BlockDev> Fetch for crate::Track<'_, '_, D> {
    fn fetch(&self, id: u64) -> Option<Group> {
        crate::Track::fetch(self, id)
    }
}

/// Serve group `id` of a track from the source the policy picks. If that
/// source turns out not to hold it after all (the card reclaimed it a
/// moment ago), the other is tried.
pub fn serve(
    camera: Option<&dyn Fetch>,
    bucket: Option<&dyn Fetch>,
    s: &Situation,
    id: u64,
) -> Option<(Source, Group)> {
    let get = |src: Source| match src {
        Source::Camera => camera.and_then(|c| c.fetch(id)).map(|g| (src, g)),
        Source::Bucket => bucket.and_then(|b| b.fetch(id)).map(|g| (src, g)),
    };
    let first = choose(s)?;
    let other = if first == Source::Camera { Source::Bucket } else { Source::Camera };
    get(first).or_else(|| get(other))
}
