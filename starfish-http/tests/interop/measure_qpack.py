"""Measure QPACK bytes and process CPU per request/response pair with pylsqpack."""

import argparse
import json
import statistics
import time
from importlib.metadata import version

import pylsqpack


def exchanges(profile, count):
    rows = []
    for i in range(count):
        path = f"/pilot/{i}".encode()
        request = [
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":authority", b"localhost:4433"),
            (b":path", path),
            (b"user-agent", b"starfish-aioquic-interop"),
        ]
        response = [(b":status", b"200"), (b"x-request-path", path)]
        if profile == "api":
            request += [(b"accept", b"application/json"), (b"x-api-version", b"2026-01")]
            response += [
                (b"content-type", b"application/json"),
                (b"cache-control", b"private, max-age=60"),
                (b"server", b"starfish"),
                (b"x-request-id", f"{i:016x}".encode()),
            ]
        rows.append((request, response))
    return rows


def direction(rows, capacity, blocked_streams, batch):
    encoder = pylsqpack.Encoder()
    decoder = pylsqpack.Decoder(capacity, blocked_streams)
    setup = encoder.apply_settings(capacity, blocked_streams)
    decoder.feed_encoder(setup)
    field_bytes, encoder_bytes, decoder_bytes = 0, len(setup), 0
    for start in range(0, len(rows), batch):
        blocks = []
        for index in range(start, min(start + batch, len(rows))):
            stream_id = 4 * index
            control, block = encoder.encode(stream_id, rows[index])
            if control:
                decoder.feed_encoder(control)
            encoder_bytes += len(control)
            field_bytes += len(block)
            blocks.append((index, block))
        # Deliver instructions first and defer section acknowledgments until
        # the batch is encoded. Each direction has its own connection state.
        for index, block in blocks:
            feedback, decoded = decoder.feed_header(4 * index, block)
            if decoded != rows[index]:
                raise ValueError(f"incorrect fields on stream {4 * index}")
            if feedback:
                encoder.feed_decoder(feedback)
            decoder_bytes += len(feedback)
    return field_bytes, encoder_bytes, decoder_bytes


def sample(requests, responses, capacity, blocked, batch, connections):
    start = time.process_time_ns()
    for _ in range(connections):
        req = direction(requests, capacity, blocked, batch)
        res = direction(responses, capacity, blocked, batch)
    elapsed = time.process_time_ns() - start
    # Every connection uses the same field sequence and starts cold.
    totals = [a + b for a, b in zip(req, res)]
    return totals, elapsed / (1000 * len(requests) * connections)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--exchanges-per-sample", type=int, default=65536,
        help="target exchange count, rounded down to whole connections (at least one)",
    )
    parser.add_argument("--samples", type=int, default=5)
    args = parser.parse_args()
    if min(args.samples, args.exchanges_per_sample) < 1:
        parser.error("sample counts must be positive")
    print(json.dumps({"pylsqpack": version("pylsqpack"), **vars(args)}))
    for profile, count, batch in [("pilot", 1, 1), ("pilot", 512, 16), ("api", 512, 16)]:
        requests, responses = zip(*exchanges(profile, count))
        connections = max(1, args.exchanges_per_sample // count)
        modes = [(0, 0), (4096, 16)]
        samples = {mode: [] for mode in modes}
        wire = {}
        for rep in range(args.samples):
            ordered_modes = modes if rep % 2 == 0 else reversed(modes)
            for mode in ordered_modes:
                sizes, cpu = sample(requests, responses, *mode, batch, connections)
                if sizes != wire.setdefault(mode, sizes):
                    raise ValueError("inconsistent wire size across repeated samples")
                samples[mode].append(cpu)
        for mode in modes:
            field, enc, dec = wire[mode]
            result = {
                "profile": profile,
                "exchanges_per_connection": count,
                "batch": batch,
                "capacity": mode[0],
                "blocked_streams": mode[1],
                "connections_per_sample": connections,
                "field_bytes": field,
                "encoder_bytes": enc,
                "decoder_bytes": dec,
                "bytes_per_exchange": (field + enc + dec) / count,
                "cpu_us_per_exchange": statistics.median(samples[mode]),
                "cpu_samples_us": samples[mode],
            }
            print(json.dumps(result), flush=True)


if __name__ == "__main__":
    main()
