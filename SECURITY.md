# Security policy

## Supported versions

Security fixes are released on the newest `vX.Y.Z` tag of `main`.
Please upgrade to the newest release before you report a problem that `CHANGELOG.md` already lists as fixed.

## Reporting a vulnerability

Please do not open a public GitHub issue for a vulnerability that is not fixed.
Write to the maintainer, Rohit Goswami, at `rgoswami@ieee.org` and include:

- the affected version, tag or commit;
- the steps that reproduce the problem, or a minimal example;
- the effect you observed and, if you have one, a proposed fix.

A report is answered within two working days and gets a first assessment within five working days.

## Scope

In scope: a message to the server of `--serve` that crashes it or writes outside its folder, and a log entry that runs code where it is shown.

Out of scope: the commands that you run with `bless`, and what they print into the log.
