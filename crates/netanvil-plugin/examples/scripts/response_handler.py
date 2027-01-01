"""Response handler generator for netanvil-rs benchmarks.

Demonstrates the on_response() callback for stateful session simulation.
Tracks response statuses and extracts a session token from headers.
"""

targets = []
counter = 0
token = None
ok_count = 0
err_count = 0


def init(target_list):
    global targets
    targets = target_list


def response_config():
    """Declare what response data we need."""
    return {"headers": True, "body": False}


def on_response(result):
    """Called after each response completes."""
    global ok_count, err_count, token
    if result.status == 200:
        ok_count += 1
        token = result.headers.get("x-session-token", token)
    else:
        err_count += 1


def generate(ctx):
    global counter
    target = targets[counter % len(targets)]
    counter += 1

    headers = [("Content-Type", "application/json")]
    if token:
        headers.append(("Authorization", "Bearer " + token))

    return {
        "method": "GET",
        "url": f"{target}/api/data?seq={counter}",
        "headers": headers,
    }
