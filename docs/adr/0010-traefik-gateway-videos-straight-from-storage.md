# Frontends reach everything through a Traefik gateway, videos straight from storage

**Status:** accepted.

The frontends (first the Android app) need one address for the catalogue and the videos, without the
admin API and the uploads behind it. **Traefik** runs as that gateway, next to RustFS in
`infra/compose.yml`, configured by files in `infra/gateway/`.

1. **An allowlist:** `GET` and `HEAD` on `/api/movies`, `/api/shows` and `/api/images` (asset server,
   without `/api`) and on files under `/final/` (RustFS). Anything else is a 404. Path segments may
   hold only letters, digits, `.`, `_` and `-`, because Traefik, axum and RustFS read encoded
   characters differently.
2. **Videos come straight from RustFS.** The manifest keys of the read API are paths on the gateway,
   and the manifests refer to their segments by relative paths, so no service has to deliver them. A
   bucket policy lets anyone read a file in `final` whose key they know; listing and writing stay
   forbidden.
3. **No login yet.** The gateway is open to the home network by default, like RustFS and Mosquitto.

## Considered Options

- **The frontends talk to the asset server and RustFS directly:** two addresses, and the asset server
  would have to open its port to the network, with the admin API on it.
- **An API backend of our own** as the gateway: code for what a proxy does by configuration.
- **nginx or Caddy:** would do as well; with Traefik a login is one middleware per route, and changed
  routes apply without a restart.
- **Docker labels** on the containers instead of `routes/gateway.yml`, so that each service brings its
  own route: not while the asset server runs natively, as it would still need the file and the rules
  would be in two places. Labels also need access to the Docker socket, which is control over the
  host; a proxy that only allows reading limits that. Worth switching once the services run as
  containers: the rules stay the same.
- **A Playback service** that delivers the videos: every byte would pass through one more program that
  adds nothing while there is no login. It stays planned for transcoding on demand.
- **Presigned URLs** from the asset server: they expire and cover one file each, while a playlist
  refers to hundreds of segments.

## Consequences

Login will be asked for at the gateway: a `forwardAuth` middleware that asks the User service, added
as the first middleware of the routers `catalogue` and `videos`. That alone is not enough:

- **The read policy on `final`** must go, and the gateway must read with credentials of its own;
  otherwise anyone who reaches RustFS gets the videos without a login.
- **RustFS's port 9000** (and the console, 9001) must no longer be open to the network.
- **Players** must send the login with every playlist and segment, not only with the first request.

Also: a new part of the read API stays unreachable until it is added to the allowlist, and so does an
image whose key has other characters (TMDB's file names don't).
