# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Isolated register and CDC endpoints for the packaged control providers."""

import json
import os
from pathlib import Path
import select
from threading import Event, Thread

def frame(watch):
    assert select.select([watch.stdout], [], [], 4)[0], "observation frame timed out"
    return json.loads(watch.stdout.readline())


def query(kind, n):
    return {"Query": {"kind": kind, "number": n}}


class Fleet:
    def __init__(self, settings, protocol, master):
        self.protocol = protocol
        self.settings = settings
        self.socket = Path(settings["sockets"]["control"])
        self.master = master
        bus, = settings["hardware"]["buses"]
        group, = bus["read_groups"]
        self.registers = {motor["id"]: self.protocol.register_file(motor["id"]) for motor in group["motors"]}
        self.events = []
        self.trigger = None
        self.stopping = Event()
        self.thread = Thread(target=self.bus)
        self.thread.start()

    def bus(self):
        pending = bytearray()
        while not self.stopping.is_set():
            if not select.select([self.master], [], [], .02)[0]:
                continue
            pending.extend(os.read(self.master, 4096))
            while len(pending) >= 4 and len(pending) >= pending[3] + 4:
                size = pending[3] + 4
                packet = bytes(pending[:size])
                del pending[:size]
                replies, writes = self.protocol.handle(packet, self.registers)
                self.events.append({"tx": packet.hex(), "writes": writes})
                if self.trigger:
                    self.trigger(packet, writes)
                for reply in replies:
                    assert os.write(self.master, reply) == len(reply)

    def call(self, client, request):
        client.stdin.write(json.dumps(request) + "\n")
        client.stdin.flush()
        return frame(client)

    def writes(self):
        return [(write["register"], write["value"]) for event in self.events for write in event["writes"]]

    def close(self):
        self.stopping.set()
        self.thread.join()
