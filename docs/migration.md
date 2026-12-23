# Migration

What has to be changed when upgrading, newest first. Changes that only add
something are not listed.

## Unreleased

### Scripts that use `test` or `leader`

- **Text results go to stdout.** They used to go to stderr. JSON results stay on
  stdout.
- **The log goes to stderr.** It used to go to stdout, where it was mixed with
  JSON results. This also applies to `agent` and `leader-server`. The progress is
  only shown as one changing line on a terminal, and otherwise as log messages.
- **There are more exit codes**: 2 for wrong arguments or a wrong configuration,
  which used to be 1, and 3 for a test that did not meet its criteria.
- **A test in which no request succeeded ends with 3.** It used to end with 0.
- With `--output json`, there is a document even if the test could not run. It
  then only has an `error`. All results have a new field `verdict`, and those of
  tests that failed have an `error`.

### Arguments

| Before | Now |
|---|---|
| `--rate-mode pid` with `--pid-metric M --pid-target V` | `--rate-mode adaptive --setpoint M=V`. The old form has been an error for a while |
| `--pid-kp`, `--pid-ki`, `--pid-kd` | `--gains KP,KI,KD`. The units have changed, see netanvil-rate-control(7), so the old values must not be used again |
| `--rate-mode ramp` | `--rate-mode adaptive`, which takes the same `--ramp-*` options |
| `--pid-min-rps`, `--pid-max-rps`, `--pid-autotune-duration` | `--min-rps`, `--max-rps`, `--autotune-duration`. The old names still work |
| `--pid-constraint` | `--limit`. The old name still works, and now has an effect |
| `--chunk-size` | `--request-size` for `stream` and `bidir`, `--response-size` for `maerts`. It had no effect |

These were ignored and are errors now:

- Options for another protocol than that of the target, such as `--method` with
  `tcp://` or `--payload` with `dns://`, even with their default values.
- Options for another rate mode, such as `--latency-limit` without `--rate-mode
  adaptive`, `--rps` with `--rate-mode step`, or any of them with `--rate-config`.
- `--persistent-ratio` and `--conn-lifetime` without `--connection-policy mixed`,
  `--delimiter` without `--framing delimiter`, and options that describe requests
  together with a plugin that generates them.
- More than one of `--payload`, `--payload-hex` and `--payload-file`.

These were ignored and have an effect now:

- `--payload`, `--payload-hex` and `--payload-file` for HTTP targets are the body.
- `--delimiter` of `leader`.

`--mode stream`, `maerts` and `bidir` without a size and payload transfer 65,535
bytes per request instead of none.

HTTP methods in lower case, such as `--method get`, are errors. They were sent as
they are, and `get` is not `GET` for a server.

### Configurations and submitted tests

- The errors above also apply to JSON: `TestConfig` and `TestSpec` with options that
  the protocol does not have are refused.
- Queued tests that contain a password or a private key fail if the leader daemon
  is restarted, as those are no longer stored.
- Leader and agents have to be of the same release.
- In Rust, `TestSpec` and the types for its rate are in `netanvil_types::spec`,
  and `generator_factory` of `netanvil-http` takes the body as another argument.
