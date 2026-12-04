"""Unit test for the Garage admin-API bootstrap script.

The chart passes headless FQDNs to connect to pods, while Garage reports its
node hostname as the bare pod name. The script must match those two views.
"""

import importlib.util
import json
import os
import pathlib
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "charts" / "microwave" / "files" / "bootstrap.py"


class Response:
    def __init__(self, payload):
        self.payload = payload

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False

    def read(self):
        return json.dumps(self.payload).encode()


def load_script():
    spec = importlib.util.spec_from_file_location("garage_bootstrap", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class GarageBootstrapTest(unittest.TestCase):
    def test_fqdn_connection_names_match_bare_garage_hostnames(self):
        os.environ.update(
            {
                "ADMIN_TOKEN": "token",
                "PODS": "garage-0.garage-headless garage-1.garage-headless garage-2.garage-headless",
                "LAYOUT": "true",
                "ZONE_PREFIX": "dc1",
                "CAPACITY_BYTES": "1000",
                "BUCKETS": "chef-cookbooks:GK0000000000000000000000:secret:owner",
            }
        )
        nodes = [
            {"id": f"node-{index}", "hostname": f"garage-{index}", "isUp": True}
            for index in range(3)
        ]
        state = {"version": 0, "roles": []}
        calls = []

        def fake_urlopen(request, timeout=5):
            url = request.full_url
            calls.append((request.get_method(), url))
            if "GetClusterStatus" in url:
                return Response({"layoutVersion": state["version"], "nodes": nodes})
            if "GetClusterLayout" in url:
                return Response({"version": state["version"], "roles": state["roles"]})
            if "UpdateClusterLayout" in url:
                state["roles"] = json.loads(request.data)["roles"]
                return Response({"version": state["version"], "roles": state["roles"]})
            if "ApplyClusterLayout" in url:
                state["version"] += 1
                return Response({})
            if "ListBuckets" in url:
                return Response([])
            if "CreateBucket" in url:
                return Response({"id": "bucket-1", "globalAliases": ["chef-cookbooks"]})
            if "ListKeys" in url:
                return Response([])
            if "ImportKey" in url or "AllowBucketKey" in url:
                return Response({})
            raise AssertionError(f"unexpected call: {url}")

        module = load_script()
        with mock.patch.object(module.urllib.request, "urlopen", fake_urlopen):
            module.main()

        self.assertTrue(any("UpdateClusterLayout" in url for _, url in calls))
        self.assertTrue(any("ApplyClusterLayout" in url for _, url in calls))
        self.assertTrue(any("CreateBucket" in url for _, url in calls))
        self.assertTrue(any("ImportKey" in url for _, url in calls))
        self.assertEqual(state["version"], 1)
        self.assertEqual(
            {role["zone"] for role in state["roles"]},
            {"dc1-0", "dc1-1", "dc1-2"},
        )


if __name__ == "__main__":
    unittest.main()
