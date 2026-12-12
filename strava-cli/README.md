# strava-cli

CLI for browsing and exporting your own Strava activities.

## Setup

Register your own API application at https://www.strava.com/settings/api,
then provide the client id/secret via flags or environment variables:

```
export STRAVA_CLIENT_ID=...
export STRAVA_CLIENT_SECRET=...
```

## Usage

```
strava-cli auth login
strava-cli auth status
strava-cli auth logout

strava-cli activity list [--after DATE] [--before DATE] [--per-page N] [--page N]
strava-cli activity show <id>
strava-cli activity export <id> [--output FILE]
```

`DATE` is either a unix timestamp or `YYYY-MM-DD`.

`auth logout` revokes the token on Strava (when client credentials are available)
before clearing it locally. `auth login` warns if `activity:read_all` was not granted.

Config (tokens) are stored at `~/.config/strava-cli/config.json`.
