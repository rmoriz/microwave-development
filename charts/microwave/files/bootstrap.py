import json
import os
import time
import urllib.request

TOKEN = os.environ["ADMIN_TOKEN"]
PODS = os.environ["PODS"].split()
# PODS are headless-service FQDNs used for HTTP; Garage reports the bare pod
# name as its hostname (gethostname()).
HOSTNAMES = {pod.split(".")[0] for pod in PODS}
LAYOUT = os.environ.get("LAYOUT", "false").lower() == "true"
ZONE_PREFIX = os.environ.get("ZONE_PREFIX", "dc1")
CAPACITY = int(float(os.environ.get("CAPACITY_BYTES", "10737418240")))
BUCKET_SPECS = [spec for spec in os.environ.get("BUCKETS", "").split() if spec]
DEADLINE = time.time() + 300

PERMISSIONS = {
    "owner": {"owner": True, "read": True, "write": True},
    "read": {"read": True},
    "write": {"write": True},
    "readwrite": {"read": True, "write": True},
}


def call(host, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(
        f"http://{host}:3903{path}",
        data=data,
        method="POST" if body is not None else "GET",
    )
    request.add_header("Authorization", f"Bearer {TOKEN}")
    if data is not None:
        request.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(request, timeout=5) as response:
        return json.load(response)


def status(host):
    return call(host, "/v2/GetClusterStatus")


def wait_for_nodes():
    last_error = None
    while time.time() < DEADLINE:
        for host in PODS:
            try:
                state = status(host)
            except Exception as error:  # noqa: BLE001 - retried below
                last_error = error
                continue
            up = {node.get("hostname") for node in state["nodes"] if node.get("isUp")}
            if HOSTNAMES.issubset(up):
                return host, state
        time.sleep(2)
    raise SystemExit(f"garage nodes did not converge: {last_error}")


def ensure_layout(host, state):
    nodes = {
        node["hostname"]: node["id"]
        for node in state["nodes"]
        if node.get("isUp") and node.get("hostname") in HOSTNAMES
    }
    if set(nodes) != HOSTNAMES:
        return False
    roles = [
        {
            "id": node_id,
            "zone": f"{ZONE_PREFIX}-{hostname.rsplit('-', 1)[-1]}",
            "capacity": CAPACITY,
            "tags": [],
        }
        for hostname, node_id in nodes.items()
    ]
    layout = call(host, "/v2/GetClusterLayout")
    have = {role["id"]: role for role in layout.get("roles", [])}
    if all(
        role["id"] in have
        and have[role["id"]].get("zone") == role["zone"]
        and have[role["id"]].get("capacity") == CAPACITY
        for role in roles
    ):
        return True
    updated = call(host, "/v2/UpdateClusterLayout", {"roles": roles})
    call(host, "/v2/ApplyClusterLayout", {"version": updated["version"] + 1})
    return False


def ensure_buckets(host):
    buckets = call(host, "/v2/ListBuckets")
    by_alias = {alias: bucket for bucket in buckets for alias in bucket.get("globalAliases", [])}
    keys = {key["id"] for key in call(host, "/v2/ListKeys")}
    for spec in BUCKET_SPECS:
        name, access, secret, permission = spec.split(":", 3)
        bucket = by_alias.get(name)
        if bucket is None:
            bucket = call(host, "/v2/CreateBucket", {"globalAlias": name})
            by_alias[name] = bucket
        if access not in keys:
            call(
                host,
                "/v2/ImportKey",
                {
                    "accessKeyId": access,
                    "secretAccessKey": secret,
                    "name": name,
                },
            )
            keys.add(access)
        call(
            host,
            "/v2/AllowBucketKey",
            {
                "bucketId": bucket["id"],
                "accessKeyId": access,
                "permissions": PERMISSIONS[permission],
            },
        )


def main():
    host, state = wait_for_nodes()
    if LAYOUT:
        while time.time() < DEADLINE:
            host, state = wait_for_nodes()
            if ensure_layout(host, state):
                break
            time.sleep(2)
    ensure_buckets(host)
    print("garage bootstrap ok")


if __name__ == "__main__":
    main()
