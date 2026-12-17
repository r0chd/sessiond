# sessiond-hooks changelog

## v0.1.0 - 2026-09-03

Initial public release of `sessiond-hooks`.

## v0.2.0 - 2026-10-06

### Fixed
- Pass hook pid as cgroup leader instead of `sessiond-hooks` pid

### Added
- Add support for cgroup delegation

## Unreleased

### Added
- `notify = "systemd"` option: the hook gets a `NOTIFY_SOCKET` and the session is committed only after it sends `READY=1`

### Changed
- configuration keys and values are now kebab-case
