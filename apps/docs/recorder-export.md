<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Recorder export v1

`onboard-recorder export <profile.json> <input.mcap>` sends selected, sealed Protobuf MCAP channels over Unix domain sockets. Run it under the principal configured for these services. Assembly supplies an approved profile, a private staging directory and the services with their expected peer UIDs. The source archive remains subject to its own collection and retention rules.

## Profile

| Field | Value |
| --- | --- |
| `scope` | `experience_id`, `source_sha256`, `destination` and `purpose`. The source SHA-256 binds the sealed archive to the experience named in all requests. |
| `producers` | Map from exact MCAP topic to the endpoint of the producer that can authorize disclosure of the entire channel, including its schema, metadata, timing and payload. |
| `asset_service` | Endpoint for the user trust domain. It is required when a producer identifies personal data in an allowed channel. |
| `receiver` | Endpoint that owns durable active exports, complete shards and receipts for the configured destination. |
| `staging_directory` | Absolute directory owned by the Recorder principal for temporary copies and the scope lock. |
| `max_staging_bytes` | Positive limit for the source snapshot and all derived shards together. |
| `io_timeout_ms` | Positive I/O deadline for each service connection. |

Each endpoint has an absolute `socket` and Linux `uid`. Recorder verifies the connected UID. Service owners authenticate clients and restrict socket access as part of assembly. Use distinct, dedicated endpoints for the authorities and receiver. There are no default endpoints. For narrower field permissions, the producer must publish a channel or an authorized projection whose complete contents fit the disclosure unit.

Recorder validates and snapshots the source, then stages independent shards with the existing MCAP extractor. A shard is identified by `topic`, `sha256` and `bytes`. A manifest contains `scope` and the shards ordered by topic. Its identity is SHA-256 of compact UTF-8 JSON with recursively sorted object keys. SHA-256 values are lowercase hexadecimal.

## Service exchange

Each control message is UTF-8 JSON preceded by a little-endian 32-bit length in bytes. A frame is at most 131072 bytes. Requests use `{"version":1,"request":{...}}` with an `operation` in the request. Replies use `{"version":1,"response":{...}}` with a `result` in the response. Each operation uses a fresh connection. The `put` exchange also carries the raw shard on that connection.

| Operation | Request fields | Response fields |
| --- | --- | --- |
| `authorize` | `scope`, `shard` | `decision` result with identical `scope` and `shard`, plus `grant`. The grant has `decision` equal to `allow`, `deny` or `unavailable`. An allow also supplies `personal_data`. |
| `begin` | `manifest`, `manifest_sha256` | `active` with the selected `transfer` identity, the same manifest hash, an array `present` of complete shard hashes verified for the scope, and an optional `receipt`. |
| `put` | `transfer`, `manifest_sha256`, shard `sha256` | `ready` with the same three fields authorizes the byte stream for that transfer. After current disclosure is confirmed, exactly the declared shard bytes follow. `stored` echoes the same identity after complete length, digest and durable storage verification. |
| `complete` | `transfer`, `manifest_sha256` | `complete` with a `receipt` after every shard in the manifest is verified and receipt storage is durable. |

The receiver binds the complete receipt to `transfer`, `manifest_sha256` and `scope`. It returns the same receipt for an exact active manifest after a retry or restart. Activating a different manifest atomically retires the previous transfer for the scope. The old transfer identity must reject all further uploads. Activating an empty manifest retires prior work without issuing a receipt. The receiver can confirm complete shards by hash within the same scope. Byte prefixes convey no admission to a replacement manifest.

Recorder queries the producer and applicable Asset service at initial selection, after a receiver accepts a shard upload and before committing or reporting a recovered receipt. Unavailable decisions pause sending and completion. If the receiver has confirmed a shard for the active manifest and the complete receipt is outstanding, Recorder returns `pending_reconciliation` with that manifest hash. A narrower result replaces the manifest with the remaining channels. The receiver has the durable state for reconciliation. Recorder keeps the invocation's staged bytes, its current receiver observations and a scope lock. Repeat the same command after an interrupted send, loss of permission availability or a lost reply.

| Exit | Result |
| --- | --- |
| 0 | `delivered`, with the complete receipt for the current manifest. |
| 75 | `paused` when authorization cannot be established, `no_authorized_data` when all channels are denied, or `pending_reconciliation` when transfer or receipt status needs a retry. |
| Other | Invalid local input or inconsistent protocol data. |

## Software verification

`tests/check.sh` runs the same CLI against independently running producer, Asset and receiver fixtures over real Unix sockets. The fixture receiver persists complete shards and receipts in its own SQLite store. The test exercises an incomplete image transfer, unavailable permission before and after storage, image withdrawal, rejection of the retired transfer, a new pose-only manifest, loss of a durable receipt and recovery after receiver restart. The test uses a synthetic MCAP. Production profiles require the authorities and receiver selected by Onboard.
