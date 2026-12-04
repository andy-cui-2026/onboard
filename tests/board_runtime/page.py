# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Read the single Console from the independent browser network namespace."""

import hashlib
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import sys
from time import monotonic, sleep
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, Request, build_opener

output = Path(sys.argv[1])
phase = sys.argv[2] if len(sys.argv) > 2 else "initial"
left_stopped = phase == "left-stopped"
url = urlsplit(sys.stdin.readline().strip())
origin = f"{url.scheme}://{url.netloc}"
headers = {"Origin": origin}
network = build_opener(ProxyHandler({}))


def request(address, path, request_headers=headers):
    try:
        with network.open(Request(address + path, headers=request_headers), timeout=2) as reply:
            return reply.status, reply.headers, reply.read()
    except HTTPError as error:
        with error:
            return error.code, error.headers, error.read()


def ready(address, path, expected=200):
    deadline = monotonic() + 6
    while True:
        status, fields, body = request(address, path)
        if status == expected:
            return fields, body
        assert status in {200, 503} and monotonic() < deadline, (path, status, body[:150])
        sleep(.02)


class SensorRows(HTMLParser):
    def __init__(self):
        super().__init__()
        self.rows = {}

    def handle_starttag(self, tag, attributes):
        if tag != "tr":
            return
        fields = dict(attributes)
        identifier = fields.get("id", "")
        if identifier.startswith("sensor-"):
            name = identifier.removeprefix("sensor-")
            assert name not in self.rows, name
            self.rows[name] = fields


status, _, contents = request(origin, "/", {})
page = contents.decode()
assert status == 200 and 'id="robot-canvas"' in page and 'id="recorder-form"' in page
sensor_rows = SensorRows()
sensor_rows.feed(page)
ports = {name: fields.get("data-preview-origin") or fields["data-tactile-origin"]
         for name, fields in sensor_rows.rows.items()}
camera_ports = {key: ports[key] for key in ("camera", "tactile-left", "tactile-right")}
assert all(urlsplit(address).hostname == url.hostname for address in ports.values())
cameras = {}
for label, lane in camera_ports.items():
    if left_stopped and label == "tactile-left":
        ready(lane, "/api/media/camera", 503)
        continue
    fields, raw = ready(lane, "/api/media/camera")
    content_type, length = ("application/octet-stream", 72) if label == "camera" else ("image/jpeg", 6)
    assert fields.get_content_type() == content_type and len(raw) == length
    cameras[label] = {"sequence": int(fields["X-Camera-Sequence"]), "binding": fields["X-Camera-Binding"]}
if left_stopped:
    before = json.loads((output / "remote-before-stop.json").read_bytes())
    for label in ("camera", "tactile-right"):
        deadline = monotonic() + 4
        first = before["cameras"][label]
        while cameras[label]["sequence"] <= first["sequence"]:
            fields, _ = ready(camera_ports[label], "/api/media/camera")
            assert monotonic() < deadline, label
            cameras[label]["sequence"] = int(fields["X-Camera-Sequence"])
        assert cameras[label]["binding"] == first["binding"], (label, first, cameras[label])
    print(json.dumps({"left_http_status": 503, "continued": cameras}))
    raise SystemExit(0)
if phase == "before-stop":
    (output / "remote-before-stop.json").write_text(json.dumps({"cameras": cameras}, indent=2) + "\n")
    raise SystemExit(0)

assert request(origin, "/", {"Host": "wrong.example"})[0] == 403
_, admission = ready(origin, "/api/preflight")
_, scopes = ready(origin, "/api/control/scopes")
expected_scopes = {"joint", "gimbal", "teaching", "playback"}
assert set(json.loads(scopes)) == expected_scopes, scopes
assert json.loads(admission)["principal"] == "fixture-client", admission
camera = camera_ports["camera"]
assert request(camera, "/api/media/robot/manifest", {"Origin": "http://wrong.example"})[0] == 403
_, model = ready(camera, "/api/media/robot/manifest")
model = json.loads(model)
control = json.loads((output / "resolved-robot-control.json").read_bytes())
assert model["binding"] == control["control"]["identity"] and len(model["meshes"]) == 53, model
_, urdf = ready(camera, "/api/media/robot/" + model["urdf"])
assert b"<robot" in urdf
_, mesh = ready(camera, "/api/media/robot/" + model["meshes"][0])
assert len(mesh) > 84
recorder = re.search(r'<meta name="recorder-origin" content="([^"]+)"', page)[1]
assert urlsplit(recorder).hostname == url.hostname
_, recording = ready(recorder, "/api/recorder/1")
assert json.loads(recording) == "Absent", recording
pressure_name = "tactile-state-" + b"fixture-sole".hex()
touch_name = "tactile-state-" + b"fixture-contact-pad".hex()
_, pressure = ready(ports[pressure_name], "/api/tactile")
_, touch = ready(ports[touch_name], "/api/tactile")
pressure = json.loads(pressure)
touch = json.loads(touch)
assert pressure["sample"]["newtons"] == 12.0
points = sensor_rows.rows[touch_name]["data-tactile-points"]
assert json.loads(points) == {"0": "fixture-thumb", "3": "fixture-palm"}
key_codes = touch["source"]["configuration"]["key_codes"]
assert len(key_codes) == 12 and [key_codes[0], key_codes[3]] == [11, 4]
assert "display_electrodes" not in touch
result = {"origin": origin, "browser_network": Path("/proc/self/ns/net").readlink().name,
          "task": json.loads(admission), "control_scopes": json.loads(scopes), "recorder": json.loads(recording),
          "pressure": pressure, "touch": touch, "cameras": cameras,
          "preview": {"meshes": len(model["meshes"]), "urdf_sha256": hashlib.sha256(urdf).hexdigest(),
                      "sample_mesh_sha256": hashlib.sha256(mesh).hexdigest()}}
(output / "console.html").write_text(page)
(output / "remote-first.json").write_text(json.dumps(result, indent=2) + "\n")
print(json.dumps(result))
