"""Example Python request generator for netanvil-rs.

Requires a build with the `python` feature flag:
  cargo run --features python --bin netanvil-cli -- test --plugin generator.py --url http://localhost:8080
"""

import json

# Variables of the module stay between calls. Every core has its own.
targets = []
counter = 0


def init(target_list):
    """Called once at startup, with the values of --url."""
    global targets
    targets = target_list


def generate(ctx):
    """Called for every request.

    `ctx` has the attributes request_id, core_id, is_sampled and session_id.
    """
    global counter
    target = targets[counter % len(targets)]
    body = {"request_id": ctx.request_id, "seq": counter, "core_id": ctx.core_id}
    request = {
        "method": "GET",
        "url": f"{target}?seq={counter}&core={ctx.core_id}",
        "headers": {
            "Content-Type": "application/json",
            # Values have to be strings.
            "X-Request-ID": str(ctx.request_id),
        },
        "body": json.dumps(body),
    }
    counter += 1
    return request


def update_targets(new_targets):
    """Optional: called when the targets change while the test runs."""
    init(new_targets)
