"""Black-box checks; helper servers may use threads, the proxy must not."""
import concurrent.futures
import fcntl
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("SOCKS_PROXY_BINARY", ROOT / "target/debug/socks-proxy"))


def receive(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise EOFError(f"received {len(data)} of {size} bytes")
        data.extend(chunk)
    return bytes(data)


class Server:
    def __init__(self, handler):
        self.socket = socket.socket()
        self.socket.bind(("127.0.0.1", 0))
        self.socket.listen()
        self.socket.settimeout(0.1)
        self.port = self.socket.getsockname()[1]
        self.stopped = threading.Event()
        self.errors = []
        self.handler = handler
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        while not self.stopped.is_set():
            try:
                peer, _ = self.socket.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            threading.Thread(target=self.serve, args=(peer,), daemon=True).start()

    def serve(self, peer):
        with peer:
            peer.settimeout(10)
            try:
                self.handler(peer)
            except (ConnectionResetError, BrokenPipeError):
                pass
            except Exception as error:
                self.errors.append(error)

    def close(self):
        self.stopped.set()
        self.thread.join(timeout=1)
        self.socket.close()
        if self.errors:
            raise AssertionError(self.errors)


def echo(peer):
    while data := peer.recv(32768):
        peer.sendall(data)


class Resolver:
    def __init__(self, mode="answer"):
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.socket.bind(("127.0.0.1", 0))
        self.socket.settimeout(0.1)
        self.port = self.socket.getsockname()[1]
        self.mode = mode
        self.queries = []
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        while not self.stopped.is_set():
            try:
                packet, source = self.socket.recvfrom(4096)
            except socket.timeout:
                continue
            self.queries.append(packet)
            if self.mode == "spoof" and len(self.queries) == 1:
                negative = packet[:2] + b"\x81\x83" + struct.pack("!HHHH", 1, 0, 0, 0) + packet[12:]
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as impostor:
                    impostor.sendto(negative, source)
                wrong_question = bytearray(negative)
                wrong_question[13] ^= 1
                self.socket.sendto(wrong_question, source)
                continue
            if self.mode == "drop" or (self.mode == "retry" and len(self.queries) < 3):
                continue
            flags = b"\x81\x83" if self.mode == "nxdomain" else b"\x81\x80"
            answer = b"\xc0\x0c\x00\x01\x00\x01\x00\x00\x00\x3c\x00\x04\x7f\x00\x00\x01"
            count = 0 if self.mode in ("nxdomain", "truncated") else 1
            if self.mode == "truncated":
                flags = b"\x83\x80"
            response = packet[:2] + flags + struct.pack("!HHHH", 1, count, 0, 0) + packet[12:]
            self.socket.sendto(response + (answer if count else b""), source)

    def close(self):
        self.stopped.set()
        self.thread.join(timeout=1)
        self.socket.close()


class Proxy:
    def __init__(self, resolver, log_level="info"):
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            self.port = reservation.getsockname()[1]
        self.logs = tempfile.TemporaryFile()
        self.process = subprocess.Popen(
            [str(BINARY), str(self.port), f"127.0.0.1:{resolver.port}"],
            stdout=subprocess.DEVNULL,
            stderr=self.logs,
            env={**os.environ, "SOCKS_PROXY_LOG": log_level},
        )
        deadline = time.monotonic() + 5
        while True:
            if self.process.poll() is not None:
                raise RuntimeError(self.log_text())
            try:
                with self.connect():
                    break
            except ConnectionRefusedError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.01)

    def connect(self):
        return socket.create_connection(("127.0.0.1", self.port), timeout=8)

    def tunnel(self, port, domain=None):
        peer = self.connect()
        peer.sendall(b"\x05\x01\x00")
        assert receive(peer, 2) == b"\x05\x00"
        peer.sendall(request(port, domain))
        reply = receive(peer, 10)
        assert reply[:4] == b"\x05\x00\x00\x01", reply
        return peer

    def log_text(self):
        return os.pread(self.logs.fileno(), 1_000_000, 0).decode()

    def wait_for_log(self, message):
        deadline = time.monotonic() + 3
        while message not in self.log_text():
            if time.monotonic() > deadline:
                raise AssertionError(f"missing {message!r}: {self.log_text()}")
            time.sleep(0.01)
        return self.log_text()

    def close(self):
        self.process.terminate()
        self.process.communicate(timeout=5)
        self.logs.close()


def request(port, domain=None):
    address = b"\x01\x7f\x00\x00\x01" if domain is None else b"\x03" + bytes([len(domain)]) + domain.encode()
    return b"\x05\x01\x00" + address + struct.pack("!H", port)


class ProxyTests(unittest.TestCase):
    def setUp(self):
        self.server = Server(echo)
        self.resolver = Resolver()
        self.proxy = Proxy(self.resolver)
        self.addCleanup(self.server.close)
        self.addCleanup(self.resolver.close)
        self.addCleanup(self.proxy.close)

    def test_connection_lifecycle_logs_without_payload(self):
        payload = b"secret-application-payload"
        with self.proxy.tunnel(self.server.port, "logs.test") as peer:
            peer.sendall(payload)
            self.assertEqual(receive(peer, len(payload)), payload)
            peer.shutdown(socket.SHUT_WR)
            self.assertEqual(peer.recv(1), b"")
        logs = self.proxy.wait_for_log("event=closed reason=finished")
        for event in ("listening", "accepted", "dns_start", "dns_answer", "connecting", "connected"):
            self.assertIn(f"event={event}", logs)
        self.assertIn('name="logs.test"', logs)
        self.assertIn(f"remote=127.0.0.1:{self.server.port}", logs)
        self.assertNotIn(payload.decode(), logs)
        self.assertRegex(logs, r"\+\d+ms INFO conn=\d+ event=connected")

    def test_dns_timeout_logs_three_correlated_attempts(self):
        self.resolver.mode = "drop"
        with self.proxy.connect() as peer:
            peer.sendall(b"\x05\x01\x00")
            receive(peer, 2)
            peer.sendall(request(self.server.port, "silent.test"))
            self.assertEqual(receive(peer, 10)[1], 4)
            self.assertEqual(peer.recv(1), b"")
        logs = self.proxy.wait_for_log("event=dns_timeout")
        sent = [line for line in logs.splitlines() if "event=dns_send" in line]
        self.assertEqual(len(sent), 3, logs)
        for attempt, line in enumerate(sent, 1):
            self.assertIn(f"attempt={attempt}/3", line)
        self.assertEqual(len({line.split("conn=")[1].split()[0] for line in sent}), 1)
        self.assertEqual(len({line.split("query=")[1].split()[0] for line in sent}), 1)
        times = [int(line.split("ms ", 1)[0][1:]) for line in sent]
        for previous, current in zip(times, times[1:]):
            self.assertGreaterEqual(current - previous, 900)
        self.assertIn("rep=04", logs)

    def test_log_levels(self):
        for level in ("off", "warn"):
            with self.subTest(level=level):
                proxy = Proxy(self.resolver, level)
                try:
                    with proxy.tunnel(self.server.port) as peer:
                        peer.sendall(b"quiet")
                        self.assertEqual(receive(peer, 5), b"quiet")
                        peer.shutdown(socket.SHUT_WR)
                        self.assertEqual(peer.recv(1), b"")
                    if level == "off":
                        self.assertEqual(proxy.log_text(), "")
                    else:
                        self.assertNotIn(" INFO ", proxy.log_text())
                        with proxy.connect() as peer:
                            peer.sendall(b"\x05\x01\x02")
                            self.assertEqual(receive(peer, 2), b"\x05\xff")
                            self.assertEqual(peer.recv(1), b"")
                        self.assertIn(" WARN ", proxy.wait_for_log("event=auth_rejected"))
                finally:
                    proxy.close()

    def test_invalid_log_level_is_reported(self):
        result = subprocess.run(
            [str(BINARY), "0", f"127.0.0.1:{self.resolver.port}"],
            capture_output=True, timeout=5,
            env={**os.environ, "SOCKS_PROXY_LOG": "noisy"},
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"SOCKS_PROXY_LOG must be", result.stderr)

    def test_logs_rejections_and_connection_errors(self):
        with self.proxy.connect() as peer:
            peer.sendall(b"\x05\x01\x02")
            self.assertEqual(receive(peer, 2), b"\x05\xff")
            self.assertEqual(peer.recv(1), b"")
        self.proxy.wait_for_log("event=auth_rejected")
        with socket.socket() as refused:
            refused.bind(("127.0.0.1", 0))
            with self.proxy.connect() as peer:
                peer.sendall(b"\x05\x01\x00")
                receive(peer, 2)
                peer.sendall(request(refused.getsockname()[1]))
                self.assertEqual(receive(peer, 10)[1], 5)
        logs = self.proxy.wait_for_log("event=connect_error")
        self.assertIn("rep=05", logs)

    @unittest.skipUnless(hasattr(fcntl, "F_SETPIPE_SZ"), "Linux pipe sizing required")
    def test_unread_log_pipe_does_not_stall_proxy(self):
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        process = subprocess.Popen(
            [str(BINARY), str(port), f"127.0.0.1:{self.resolver.port}"],
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
            env={**os.environ, "SOCKS_PROXY_LOG": "debug"},
        )
        try:
            fcntl.fcntl(process.stderr.fileno(), fcntl.F_SETPIPE_SZ, 4096)
            deadline = time.monotonic() + 5
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=2):
                        break
                except ConnectionRefusedError:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
            for _ in range(300):
                with socket.create_connection(("127.0.0.1", port), timeout=2) as peer:
                    peer.sendall(b"\x05\x01\x02")
                    self.assertEqual(receive(peer, 2), b"\x05\xff")
                    self.assertEqual(peer.recv(1), b"")
            self.assertIsNone(process.poll())
        finally:
            process.terminate()
            process.communicate(timeout=5)

    def test_authentication_rejection(self):
        with self.proxy.connect() as peer:
            peer.sendall(b"\x05\x02\x01\x02")
            self.assertEqual(receive(peer, 2), b"\x05\xff")
            self.assertEqual(peer.recv(1), b"")

    def test_fragmented_handshake_and_request(self):
        with self.proxy.connect() as peer:
            for byte in b"\x05\x03\x02\x00\x01":
                peer.sendall(bytes([byte]))
                time.sleep(0.005)
            self.assertEqual(receive(peer, 2), b"\x05\x00")
            for byte in request(self.server.port):
                peer.sendall(bytes([byte]))
                time.sleep(0.005)
            self.assertEqual(receive(peer, 10)[1], 0)
            peer.sendall(b"fragmented")
            self.assertEqual(receive(peer, 10), b"fragmented")

    def test_pipelining_and_client_half_close(self):
        with self.proxy.connect() as peer:
            payload = os.urandom(200_000)
            peer.sendall(b"\x05\x01\x00" + request(self.server.port) + payload)
            peer.shutdown(socket.SHUT_WR)
            self.assertEqual(receive(peer, 2), b"\x05\x00")
            reply = receive(peer, 10)
            self.assertEqual(reply[1], 0)
            self.assertNotEqual(reply[8:10], b"\x00\x00")
            self.assertEqual(receive(peer, len(payload)), payload)
            self.assertEqual(peer.recv(1), b"")

    def test_remote_half_close_keeps_upload_open(self):
        uploaded = []
        finished = threading.Event()

        def handler(peer):
            peer.sendall(b"hello")
            peer.shutdown(socket.SHUT_WR)
            data = bytearray()
            while chunk := peer.recv(8192):
                data.extend(chunk)
            uploaded.append(bytes(data))
            finished.set()

        server = Server(handler)
        self.addCleanup(server.close)
        with self.proxy.tunnel(server.port) as peer:
            self.assertEqual(receive(peer, 5), b"hello")
            self.assertEqual(peer.recv(1), b"")
            peer.sendall(b"after EOF")
            peer.shutdown(socket.SHUT_WR)
            self.assertTrue(finished.wait(3))
            self.assertEqual(uploaded, [b"after EOF"])

    def test_protocol_errors(self):
        for packet, expected in [
            (b"\x05\x02\x00\x01", 7),
            (b"\x05\x01\x00\x04", 8),
            (b"\x05\x01\x01\x01", 1),
            (b"\x05\x01\x00\x03\x00\x00\x50", 4),
        ]:
            with self.subTest(packet=packet), self.proxy.connect() as peer:
                peer.sendall(b"\x05\x01\x00")
                self.assertEqual(receive(peer, 2), b"\x05\x00")
                peer.sendall(packet)
                self.assertEqual(receive(peer, 10)[1], expected)
                self.assertEqual(peer.recv(1), b"")

    def test_connection_refused(self):
        with socket.socket() as reserved:
            reserved.bind(("127.0.0.1", 0))
            port = reserved.getsockname()[1]
        with self.proxy.connect() as peer:
            peer.sendall(b"\x05\x01\x00")
            receive(peer, 2)
            peer.sendall(request(port))
            self.assertEqual(receive(peer, 10)[1], 5)

    def test_ignores_spoofed_and_mismatched_dns_responses(self):
        self.resolver.mode = "spoof"
        with self.proxy.tunnel(self.server.port, "real.test") as peer:
            peer.sendall(b"valid")
            self.assertEqual(receive(peer, 5), b"valid")
        self.assertEqual(len(self.resolver.queries), 2)

    def test_domains_and_retries(self):
        self.resolver.mode = "retry"
        with self.proxy.tunnel(self.server.port, "example.test") as peer:
            peer.sendall(b"resolved")
            self.assertEqual(receive(peer, 8), b"resolved")
        self.assertEqual(len(self.resolver.queries), 3)
        self.assertTrue(all(packet[-4:] == b"\x00\x01\x00\x01" for packet in self.resolver.queries))

    def test_dns_failures(self):
        for mode in ("nxdomain", "truncated", "drop"):
            self.resolver.mode = mode
            before = len(self.resolver.queries)
            with self.subTest(mode=mode), self.proxy.connect() as peer:
                peer.sendall(b"\x05\x01\x00")
                receive(peer, 2)
                peer.sendall(request(self.server.port, "missing.test"))
                with self.proxy.tunnel(self.server.port) as other:
                    other.sendall(b"unaffected")
                    self.assertEqual(receive(other, 10), b"unaffected")
                self.assertEqual(receive(peer, 10)[1], 4)
                self.assertEqual(peer.recv(1), b"")
            self.assertEqual(len(self.resolver.queries) - before, 3 if mode == "drop" else 1)

    def test_parallel_domain_connections(self):
        def exchange(index):
            message = f"domain-{index}".encode()
            with self.proxy.tunnel(self.server.port, f"host{index}.test") as peer:
                peer.sendall(message)
                self.assertEqual(receive(peer, len(message)), message)

        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(exchange, range(20)))
        ids = [packet[:2] for packet in self.resolver.queries]
        self.assertEqual(len(ids), 20)
        self.assertEqual(len(set(ids)), 20)

    def test_parallel_large_transfers(self):
        def transfer(index):
            payload = bytes([index]) * 1_000_000
            with self.proxy.tunnel(self.server.port) as peer:
                sender = threading.Thread(target=lambda: peer.sendall(payload))
                sender.start()
                try:
                    self.assertEqual(receive(peer, len(payload)), payload)
                finally:
                    sender.join(timeout=8)
                peer.shutdown(socket.SHUT_WR)
                self.assertEqual(peer.recv(1), b"")

        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(transfer, range(8)))

    def test_slow_reader_backpressure_and_recovery(self):
        payload = os.urandom(4_000_000)
        sent = threading.Event()

        def handler(peer):
            peer.sendall(payload)
            peer.shutdown(socket.SHUT_WR)
            sent.set()
            while peer.recv(8192):
                pass

        server = Server(handler)
        self.addCleanup(server.close)
        with self.proxy.tunnel(server.port) as peer:
            time.sleep(0.15)
            with self.proxy.tunnel(self.server.port) as other:
                other.sendall(b"parallel")
                self.assertEqual(receive(other, 8), b"parallel")
            self.assertEqual(receive(peer, len(payload)), payload)
            self.assertEqual(peer.recv(1), b"")
            peer.shutdown(socket.SHUT_WR)
            self.assertTrue(sent.wait(2))

    def test_independent_bidirectional_streams(self):
        upload = os.urandom(2_000_000)
        download = os.urandom(2_000_000)
        received = []
        done = threading.Event()

        def handler(peer):
            writer = threading.Thread(target=lambda: peer.sendall(download))
            writer.start()
            received.append(receive(peer, len(upload)))
            writer.join(timeout=5)
            peer.shutdown(socket.SHUT_WR)
            done.set()

        server = Server(handler)
        self.addCleanup(server.close)
        with self.proxy.tunnel(server.port) as peer:
            writer = threading.Thread(target=lambda: peer.sendall(upload))
            writer.start()
            self.assertEqual(receive(peer, len(download)), download)
            writer.join(timeout=5)
            peer.shutdown(socket.SHUT_WR)
            self.assertTrue(done.wait(2))
            self.assertEqual(received, [upload])

    def test_disconnect_does_not_break_other_clients(self):
        for _ in range(20):
            with self.proxy.tunnel(self.server.port) as peer:
                peer.sendall(b"disconnect")
        with self.proxy.tunnel(self.server.port) as peer:
            peer.sendall(b"still alive")
            self.assertEqual(receive(peer, 11), b"still alive")

    def test_cli_rejects_invalid_arguments(self):
        for args in ([], ["-1"], ["65536"], ["1234", "[::1]:53"], ["1234", "localhost:53"], ["1234", "1.1.1.1:53", "extra"]):
            with self.subTest(args=args):
                result = subprocess.run([str(BINARY), *args], capture_output=True, timeout=2)
                self.assertEqual(result.returncode, 2)
                self.assertIn(b"usage:", result.stderr)

    @unittest.skipUnless(Path("/proc/self/status").exists(), "Linux /proc required")
    def test_bounded_memory_and_cpu_when_reader_stalls(self):
        def flood(peer):
            chunk = b"x" * 65536
            while True:
                peer.sendall(chunk)

        server = Server(flood)
        self.addCleanup(server.close)

        def metrics():
            status = Path(f"/proc/{self.proxy.process.pid}/status").read_text()
            rss = next(int(line.split()[1]) for line in status.splitlines() if line.startswith("VmRSS:"))
            stat = Path(f"/proc/{self.proxy.process.pid}/stat").read_text().split()
            return rss, int(stat[13]) + int(stat[14])

        with self.proxy.tunnel(server.port) as peer:
            time.sleep(0.2)
            rss_before, ticks_before = metrics()
            time.sleep(0.4)
            rss_after, ticks_after = metrics()
            self.assertLess(rss_after - rss_before, 2048)
            self.assertLessEqual(ticks_after - ticks_before, 3)
            self.assertEqual(receive(peer, 1024), b"x" * 1024)

    @unittest.skipUnless(Path("/proc/self/stat").exists(), "Linux /proc required")
    def test_single_thread_and_idle_cpu(self):
        def ticks():
            fields = Path(f"/proc/{self.proxy.process.pid}/stat").read_text().split()
            return int(fields[13]) + int(fields[14])

        self.resolver.mode = "drop"
        with self.proxy.connect() as peer:
            peer.sendall(b"\x05\x01\x00")
            receive(peer, 2)
            peer.sendall(request(self.server.port, "waiting.test"))
            start = ticks()
            time.sleep(0.3)
            self.assertLessEqual(ticks() - start, 3)
            self.assertEqual(len(list(Path(f"/proc/{self.proxy.process.pid}/task").iterdir())), 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)
