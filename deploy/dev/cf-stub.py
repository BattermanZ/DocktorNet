"""Stateful stand-in for the Cloudflare DNS API, for the dev stack only.

Serves the calls CloudflareClient makes (zone, list the whole zone or by
type, name or exact comment, create, update, get, delete) with Cloudflare's
response envelope, keeps records in memory, and logs every write. A list is
always one page. It also answers the token check and the zone settings read
that scripts/backup_external_state.sh makes.

It serves every zone CF_STUB_ZONES lists, as comma-separated id=name pairs.
Each zone holds its own records, and a name is unique within its zone.
GET /_stub/records lists what it holds, each record with its zone_id.

Standard library only, so it runs on a stock python image.
"""

import json
import os
import re
import sys
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock
from urllib.parse import parse_qs, urlparse

TOKEN = os.environ.get("CF_STUB_TOKEN", "dev-cf-token")
ZONES = dict(
    pair.strip().split("=", 1)
    for pair in os.environ.get("CF_STUB_ZONES", "dev-zone=dev.test").split(",")
    if pair.strip()
)
PORT = int(os.environ.get("CF_STUB_PORT", "8080"))

TOKEN_VERIFY_PATH = "/client/v4/user/tokens/verify"
ZONE_SETTINGS_PATH = re.compile(r"^/client/v4/zones/([^/]+)/settings$")
RECORD_LIST_PATH = re.compile(r"^/client/v4/zones/([^/]+)/dns_records/?$")
RECORD_ITEM_PATH = re.compile(r"^/client/v4/zones/([^/]+)/dns_records/([^/]+)$")
ZONE_PATH = re.compile(r"^/client/v4/zones/([^/]+)$")

# zone id -> record id -> record
records = {zone_id: {} for zone_id in ZONES}
lock = Lock()


def log(message):
    print(f"cf-stub: {message}", file=sys.stderr, flush=True)


def ok(result):
    return 200, {"success": True, "errors": [], "messages": [], "result": result}


def error(status, code, message):
    return status, {
        "success": False,
        "errors": [{"code": code, "message": message}],
        "messages": [],
        "result": None,
    }


def not_found():
    return error(404, 81044, "Record does not exist.")


def no_zone():
    return error(404, 7003, "Could not route to the requested path")


def name_conflict():
    return error(400, 81053, "An A, AAAA, or CNAME record with that host already exists.")


def normalise(name):
    return name.lower().rstrip(".")


def record_from(body, record_id):
    return {
        "id": record_id,
        "type": body["type"],
        "name": normalise(body["name"]),
        "content": body["content"],
        "proxied": bool(body.get("proxied", False)),
        "ttl": int(body.get("ttl", 1)),
        # Like Cloudflare, a write without a comment leaves none.
        "comment": body.get("comment"),
    }


def name_taken(zone, name, except_id=None):
    return any(r["name"] == name and r["id"] != except_id for r in zone.values())


def zone_of(pattern, path):
    """The match and the records of the served zone `path` names, if any."""
    match = pattern.match(path)
    if not match:
        return None, None
    return match, records.get(match.group(1))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def send(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def body(self):
        length = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(length) or b"{}")

    def authorized(self):
        return self.headers.get("Authorization") == f"Bearer {TOKEN}"

    def dispatch(self, method):
        url = urlparse(self.path)
        if method == "GET" and url.path == "/_stub/records":
            with lock:
                held = [
                    dict(r, zone_id=zone_id)
                    for zone_id, zone in records.items()
                    for r in zone.values()
                ]
                return self.send(200, sorted(held, key=lambda r: (r["zone_id"], r["name"])))
        if not self.authorized():
            return self.send(*error(403, 10000, "Authentication error"))
        with lock:
            self.send(*self.route(method, url))

    def route(self, method, url):
        if url.path == TOKEN_VERIFY_PATH and method == "GET":
            return ok({"id": "dev-token", "status": "active"})

        match = ZONE_PATH.match(url.path)
        if match and method == "GET":
            zone_id = match.group(1)
            if zone_id not in ZONES:
                return no_zone()
            return ok({"id": zone_id, "name": ZONES[zone_id]})

        match, zone = zone_of(ZONE_SETTINGS_PATH, url.path)
        if match and method == "GET":
            return ok([]) if zone is not None else no_zone()

        match, zone = zone_of(RECORD_LIST_PATH, url.path)
        if match:
            if zone is None:
                return no_zone()
            if method == "GET":
                query = parse_qs(url.query)
                wanted_type = query.get("type", [None])[0]
                wanted_name = query.get("name", [None])[0]
                wanted_comment = query.get("comment.exact", [None])[0]
                found = [
                    r
                    for r in zone.values()
                    if (wanted_type is None or r["type"] == wanted_type)
                    and (wanted_name is None or r["name"] == normalise(wanted_name))
                    # Cloudflare's comment filters ignore case.
                    and (
                        wanted_comment is None
                        or (r["comment"] or "").lower() == wanted_comment.lower()
                    )
                ]
                status, payload = ok(found)
                payload["result_info"] = {
                    "page": 1,
                    "per_page": len(found),
                    "count": len(found),
                    "total_count": len(found),
                    "total_pages": 1,
                }
                return status, payload
            if method == "POST":
                record = record_from(self.body(), uuid.uuid4().hex)
                zone_id = match.group(1)
                if name_taken(zone, record["name"]):
                    log(f"create rejected, {record['name']} already exists in {zone_id}")
                    return name_conflict()
                zone[record["id"]] = record
                log(f"created {record['id']} in {zone_id} {record['name']} -> {record['content']} comment={record['comment']!r}")
                return ok(record)

        match, zone = zone_of(RECORD_ITEM_PATH, url.path)
        if match:
            if zone is None:
                return no_zone()
            zone_id, record_id = match.group(1), match.group(2)
            if record_id not in zone:
                return not_found()
            if method == "GET":
                return ok(zone[record_id])
            if method == "PUT":
                record = record_from(self.body(), record_id)
                if name_taken(zone, record["name"], except_id=record_id):
                    return name_conflict()
                zone[record_id] = record
                log(f"updated {record_id} in {zone_id} {record['name']} -> {record['content']} comment={record['comment']!r}")
                return ok(record)
            if method == "DELETE":
                removed = zone.pop(record_id)
                log(f"deleted {record_id} from {zone_id} {removed['name']}")
                return ok({"id": record_id})

        return error(404, 7003, "Could not route to the requested path")

    def do_GET(self):
        self.dispatch("GET")

    def do_POST(self):
        self.dispatch("POST")

    def do_PUT(self):
        self.dispatch("PUT")

    def do_DELETE(self):
        self.dispatch("DELETE")


if __name__ == "__main__":
    for zone_id, name in ZONES.items():
        log(f"serving zone {zone_id} ({name}) on :{PORT}")
    ThreadingHTTPServer(("0.0.0.0", PORT), Handler).serve_forever()
