#!/usr/bin/env python3
"""Spec traceability: which tests check which rules of SPEC.md.

Rules are **R<section>.<n>** and invariants **I<n>** in SPEC.md. A test
names what it checks with a comment right above it:

    // spec: R7.5, I2
    #[test]
    fn scan_rejects_stale_record_with_matching_size() {

(scripts use `# spec: …`). This prints every rule with its tests and lists
the rules no test names. It fails (exit 1) if a tag names a rule that does
not exist, or if a rule is defined twice. With --strict it also fails when
any rule is untested.
"""
import glob
import os
import re
import sys

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
spec = open(os.path.join(root, 'SPEC.md')).read()

ids = re.findall(r'^- \*\*((?:R\d+\.\d+)|(?:I\d+))\*\*', spec, flags=re.M)
errors = [f'SPEC.md defines {i} more than once' for i in sorted(set(ids)) if ids.count(i) > 1]
rules = list(dict.fromkeys(ids))

files = glob.glob(os.path.join(root, 'crates/**/*.rs'), recursive=True) + glob.glob(os.path.join(root, 'scripts/*.sh'))
tests = {r: [] for r in rules}
for f in sorted(files):
    lines = open(f).read().split('\n')
    for n, line in enumerate(lines):
        m = re.match(r'\s*(?://|#) spec: (.*)$', line)
        if not m:
            continue
        name = os.path.relpath(f, root)
        for later in lines[n + 1:n + 6]:
            fm = re.search(r'fn (\w+)\(', later)
            if fm:
                name += '::' + fm.group(1)
                break
        for tag in re.findall(r'\b(R\d+\.\d+|I\d+)\b', m.group(1)):
            if tag in tests:
                tests[tag].append(name)
            else:
                errors.append(f'{name}: tag {tag} is not a rule in SPEC.md')

untested = [r for r in rules if not tests[r]]
for r in rules:
    print(f'{r:6} {len(tests[r]):2}  ' + (', '.join(t.split('::')[-1] for t in tests[r]) or '-'))
print(f'\n{len(rules) - len(untested)}/{len(rules)} rules and invariants have tests.')
if untested:
    print('Untested: ' + ', '.join(untested))
for e in errors:
    print('error: ' + e, file=sys.stderr)
sys.exit(1 if errors or ('--strict' in sys.argv and untested) else 0)
