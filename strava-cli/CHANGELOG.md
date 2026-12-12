# Changelog

## [0.2.0] — 2026-12-12

### Changed
- `activity list` TYPE column shows `sport_type`; Strava deprecated `type`, and newer
  sport types (Padel, Hybrid Racing, …) only appear in `sport_type`.
- `auth logout` revokes the token on Strava (`POST /oauth/revoke`) before clearing it
  locally. If the revoke fails, local tokens are kept so it can be retried.

### Added
- `auth login` warns when `activity:read_all` was not granted, since private activities
  will then be missing.

## [0.1.0] — 2026-08-02

- Initial release: `auth login` (OAuth via local callback), `status`, `logout` with
  automatic token refresh; `activity list` (`--after`/`--before`, paging, `--json`),
  `show` and `export`.
