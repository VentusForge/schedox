# Schedox

Schedule and run ephemeral Docker containers via cron and automatically report execution status.

Schedox starts existing containers in a Docker Compose project on a cron schedule. When a container has a Healthchecks UUID, Schedox reports the start and the result to [Healthchecks.io](https://healthchecks.io) or to a self-hosted instance.

Each Compose project gets its own Schedox instance. It only sees containers that carry the same project label and share at least one network with it.

## Labels on the cron container

| Label | Example | Meaning |
| --- | --- | --- |
| `schedox.enabled` | `true` | Required, exactly `true`. This is how the container is recognized again after Compose recreates it with a new ID. |
| `schedox.schedule` | `0 3 * * *` | Required. Five fields: minute, hour, day of month, month, day of week. A sixth field at the front is the second. |
| `schedox.hcio_uuid` | UUID of the check | Optional. Without a valid UUID the job runs and sends no report. |

The stable key of a job is the Compose project, the service, and the replica number. When the container ID changes, the next run time stays the same.

## Environment variables on Schedox

| Variable | Default | Meaning |
| --- | --- | --- |
| `DOCKER_HOST` | `unix:///var/run/docker.sock` | Docker socket or proxy, for example `tcp://socket-proxy:2375` or `http://socket-proxy:2375` |
| `HEALTHCHECKS_BASE_URL` | `https://healthchecks.io` | Root of the instance. The client builds `/ping/<uuid>` from it. |
| `ALLOW_INSECURE_HTTP` | `false` | Must be a boolean (`true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`). Required to use a plain `http://` URL in `HEALTHCHECKS_BASE_URL`, for example `http://healthchecks:8000` to reach a Healthchecks container directly. Pings and logs are then sent unencrypted. |
| `LOG_LEVEL` | `info` | `trace`, `debug`, `info`, `warn`, `error`, `fatal` |
| `TZ` | `UTC` | IANA time zone of the cron expression, for example `Europe/Berlin` |
| `SCAN_INTERVAL` | `15s` | Interval at which new and recreated containers are read. `15s`, `1m`, or `1h`. |
| `JOB_TIMEOUT` | `1h` | After this a failure signal is sent. The container is not stopped. |
| `MAX_PARALLEL` | `32` | Concurrent runs in this project |
| `COMPOSE_PROJECT_NAME` | detected | Overrides the project label of Schedox |
| `SCHEDOX_CONTAINER_ID` | detected | Only needed when the ID of the Schedox container cannot be read from `/proc` |

`fatal` shows errors only. The logging library has no separate fatal level, so `fatal` and `error` filter the same way.

## Flow

1. Every `SCAN_INTERVAL`, Schedox reads containers with `schedox.enabled=true` in its own Compose project.
2. At the scheduled time it resolves the current container ID again and starts the container.
3. Schedox waits until the process exits.
4. When a UUID is set:
   - `POST {HEALTHCHECKS_BASE_URL}/ping/{uuid}/start`
   - then `POST .../ping/{uuid}/{exitcode}` with a short report and the last log lines
   - on a start failure, a missing container, or a timeout, `POST .../ping/{uuid}/fail`

The base URL comes only from the environment. A label cannot redirect the report to another host. Redirects are not followed.

Missed runs are not caught up. Restarting Schedox does not trigger an immediate run. If the same job is still running, the new occurrence is skipped.

## Cron container

The command must exit, and `restart` must be `no`. Otherwise Schedox never sees an end and reports a failure after `JOB_TIMEOUT`. The last 100 log lines are sent to Healthchecks; the job should not print secrets there.

The container must exist before it can be started. In the example it belongs to the `cron` profile, so `docker compose up` does not run it on its own:

```bash
docker compose up -d
docker compose --profile cron create backup
```

`create` leaves the container stopped. After `docker compose up --force-recreate` the running Schedox instance picks up the new ID on the next scan.

Schedox and the cron job must share a network. Schedox also needs outbound HTTPS to the Healthchecks URL.

## Socket proxy

The included `compose.yaml` talks to the Docker API through [tecnativa/docker-socket-proxy](https://github.com/Tecnativa/docker-socket-proxy). `CONTAINERS=1` allows reading the list, inspect, and logs. `POST=1` is required with this proxy because it rejects every request other than GET before it evaluates the finer `ALLOW_START` permission. `POST=1` therefore allows every POST under `/containers`, including create, stop, and kill, not only start. `EXEC` and every other section stay off. Schedox itself starts only containers that match the label, the project, and a shared network.

The proxy is attached only to the internal `schedox` network and publishes no port. Schedox is also attached to the project network of the jobs.

A direct socket works as well. It exposes the full Docker API:

```yaml
services:
  schedox:
    build: .
    user: "0:0"
    environment:
      LOG_LEVEL: info
      TZ: Europe/Berlin
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
```

The image runs as user 65532. The Unix socket requires write access to the socket file, so the Compose example sets `user: "0:0"`.

## Build and test

```bash
cargo test
docker compose build
```

Pull requests run `cargo fmt --check`, Clippy, and `cargo test --locked` in the code-check workflow.
