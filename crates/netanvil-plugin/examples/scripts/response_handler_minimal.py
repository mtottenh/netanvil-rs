"""Minimal response handler — status check only, no headers/body.

Optimal fast path: on_response receives only the fixed numeric fields.
"""

targets = []
counter = 0
ok_count = 0


def init(target_list):
    global targets
    targets = target_list


def response_config():
    """Explicitly declare: no headers, no body needed."""
    return {"headers": False, "body": False}


def on_response(result):
    global ok_count
    if result.status == 200:
        ok_count += 1


def generate(ctx):
    global counter
    target = targets[counter % len(targets)]
    counter += 1
    return {"method": "GET", "url": f"{target}/api/data?seq={counter}"}
