"""Orders that are signed with a secret, for an API that checks signatures.

Shows what Python is good for here: the standard library does the work. If the
server hands out a session token, all further requests carry it.
"""

import hashlib
import hmac
import json
import os
import random
import time
import uuid

# An agent takes it from its own environment.
SECRET = os.environ.get("API_SECRET", "secret").encode()
ITEMS = ["book", "lamp", "chair", "desk"]

base = None
token = None


def init(targets):
    global base
    base = targets[0].rstrip("/")


def generate(ctx):
    order = {
        "id": str(uuid.uuid4()),
        "items": random.choices(ITEMS, weights=[6, 2, 1, 1], k=3),
    }
    body = json.dumps(order).encode()
    timestamp = str(int(time.time()))
    signature = hmac.new(SECRET, timestamp.encode() + b"." + body, hashlib.sha256)

    headers = {
        "Content-Type": "application/json",
        "X-Timestamp": timestamp,
        "X-Signature": signature.hexdigest(),
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    return {"method": "POST", "url": f"{base}/orders", "headers": headers, "body": body}


def response_config():
    """Optional: which data `on_response` needs."""
    return {"headers": True, "body": False}


def on_response(result):
    """Optional: called with the result of every request."""
    global token
    # Names of response headers are in lower case.
    token = result.headers.get("x-session-token", token)
