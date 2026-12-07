"""HTTP regressions against a private corpus and a private SQLite database."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest

BINARY = Path(__file__).resolve().parents[1] / "target/release/les-forest"


class Server:
    def __init__(self, base, root, binary=BINARY, worker=None):
        self.base = base
        self.root = root
        self.db = base / "index.sqlite"
        self.process = None
        self.binary = binary
        self.worker = worker

    def start(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        tools = self.base / "tools"
        tools.mkdir(exist_ok=True)
        if self.worker:
            (tools / "les-embed.py").write_text(self.worker)
            if not (tools / "python3").exists():
                (tools / "python3").symlink_to(sys.executable)
        self.process = subprocess.Popen(
            [self.binary, "--root", self.root, "--db", self.db, "--port", str(self.port)],
            cwd=self.base, env={**os.environ, "PATH": str(tools), "HF_HUB_OFFLINE": "1"},
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        return self.wait_ready()

    def stop(self):
        if self.process is not None:
            self.process.terminate()
            self.process.wait(timeout=5)
            self.process = None

    def wait_ready(self):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError("Forest stopped during indexing")
            try:
                status = self.request("/api/status")
                if status["phase"] == "ready" and Path(status["root"]) == self.root:
                    return status
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(.025)
        raise TimeoutError("Index did not become ready")

    def request(self, route, payload=None, expected=200):
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=8)) as client:
            client.request("GET" if payload is None else "POST", route,
                           None if payload is None else json.dumps(payload),
                           {"Content-Type": "application/json"})
            response = client.getresponse()
            body = response.read().decode()
            if response.status != expected:
                raise AssertionError((route, response.status, body))
            if expected != 200: return body
            return json.loads(body)

    def plan(self):
        return self.request("/api/organize/plan")

    def apply(self, mode, plan=None, expected=200):
        plan = plan or self.plan()
        return self.request("/api/organize/apply", {
            "mode": mode, "revision": plan["revision"], "include_folders": [],
            "target_root": plan["default_target_root"]}, expected)

    def undo(self):
        return self.request("/api/organize/undo", {"revision": self.plan()["revision"]})


class ForestTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="les-forest-test-")
        self.addCleanup(scratch.cleanup)
        self.base = Path(scratch.name).resolve()
        self.root = self.base / "папка A"
        self.root.mkdir()
        self.src = self.root / "notes.txt"
        self.src.write_text("before")
        self.server = Server(self.base, self.root)
        self.addCleanup(self.server.stop)
        self.status = self.server.start()

    def sql(self, sql):
        with contextlib.closing(sqlite3.connect(self.server.db)) as conn:
            with conn:
                return conn.execute(sql).fetchall()

    def destination(self):
        return Path(self.sql("SELECT dst FROM organize_log")[0][0])

    def test_current_original_and_fact_past_initial_preview(self):
        self.src.write_text("x" * 7400 + "\nВысота опоры 29 метров.")
        reply = self.server.request("/api/file/1/ask", {"question": "высота опоры"})
        self.assertEqual(reply["read_mode"], "direct_original")
        self.assertTrue(reply["source_changed"])
        self.server.request("/api/file/1/open", {}, expected=409)
        self.assertTrue(reply["partial"])
        self.assertTrue(any("29 метров" in hit["text"] for hit in reply["citations"]))
        missing = self.server.request("/api/file/1/ask", {"question": "вентилятор"})
        self.assertEqual(missing["citations"], [])
        self.assertIn("совпадений", missing["coverage_note"])
        self.src.unlink()
        self.server.request("/api/file/1/ask", {"question":"высота"}, expected=403)

    def test_file_id_is_never_rebound_after_root_switch(self):
        old = self.server.request("/api/search")["hits"][0]["id"]
        self.assertFalse(self.server.request(f"/api/file/{old}/ask", {"question": "before"})["source_changed"])
        next_root = self.base / "other"
        next_root.mkdir()
        (next_root / self.src.name).write_text("different original")
        self.server.request("/api/switch-root", {"path":str(next_root)}, 202)
        self.server.root = next_root
        self.server.wait_ready()
        self.assertNotEqual(self.server.request("/api/search")["hits"][0]["id"], old)
        self.server.request(f"/api/file/{old}/raw", expected=404)
        self.server.request(f"/api/file/{old}/ask", {"question":"before"}, expected=404)

    def test_scoped_search_checks_files_beyond_first_page(self):
        for sub in ('older', 'newer'):
            (self.root / sub).mkdir()
        old = self.root / 'older' / 'unique.txt'
        old.write_text('shared matching reference', encoding='utf-8')
        os.utime(old, (10, 10))
        for index in range(5):
            (self.root / 'newer' / f'doc{index}.txt').write_text(f'shared {index}')
        self.server.stop()
        self.server.start()
        self.assertNotEqual(self.server.request('/api/search?limit=1')['hits'][0]['name'], old.name)
        for query in ('', '&q=shared'):
            result = self.server.request('/api/search?limit=1&folder=older' + query)
            self.assertEqual([item['name'] for item in result['hits']], [old.name])
        result = self.server.request('/api/search?q=shared&all=true')
        self.assertEqual(len([h for h in result['hits'] if h['match_kind'] != 'semantic']), 6)

    def test_hash_collapse_preserves_matching_name_and_undo(self):
        (self.root / "other.txt").write_text("before")
        (self.root / "separate.txt").write_text("independent")
        self.server.request("/api/reindex", {}, 202)
        self.server.wait_ready()
        groups = self.server.request("/api/search?dups=collapse")
        self.assertEqual((groups["total"], len(groups["hits"])), (2, 2))
        copies = self.server.request("/api/search?dups=1")
        self.assertEqual({h["name"] for h in copies["hits"]}, {"notes.txt", "other.txt"})
        ranked = self.server.request("/api/search?q=other&dups=collapse")
        self.assertEqual(ranked["hits"][0]["name"], "other.txt")
        self.assertEqual(self.server.apply("copy")["applied"], 3)
        self.assertEqual(self.server.undo()["restored"], 3)
        self.assertTrue(self.src.exists())

    def test_semantic_selection_follows_folder(self):
        other = self.base / "other"
        other.mkdir()
        self.server.request("/api/switch-root", {"path": str(other)}, 202)
        self.server.root = other
        self.assertFalse(self.server.wait_ready()["semantic_enabled"])
        self.server.request("/api/switch-root", {"path": str(self.root)}, 202)
        self.server.root = self.root
        self.assertTrue(self.server.wait_ready()["semantic_enabled"])

    def test_missing_model(self):
        self.assertEqual((self.status["neural_done"], self.status["neural_total"], self.status["vec_bytes"]), (0,1,0))
        self.assertEqual(self.sql("SELECT count(vec) FROM files"), [(0,)])

    def test_vector_shape_and_saved_count(self):
        stub = """import json,sys
print('{"ready":true}',flush=True)
for line in sys.stdin:
    batch = json.loads(line)['texts']
    print(json.dumps({'vectors':[[0]*DIM for text in batch]}),flush=True)
"""
        for dim, count in [(383, 0), (384, 1)]:
            self.server.stop()
            self.server.worker = stub.replace("DIM", str(dim))
            status = self.server.start()
            self.assertEqual(status["neural_done"], count)
            self.assertEqual(status["vec_bytes"], 384*count)
            self.assertEqual(self.sql("SELECT count(vec) FROM files"), [(count,)])

    def test_failed_sqlite_vector_write(self):
        self.server.stop()
        self.sql("CREATE TRIGGER reject_vector BEFORE UPDATE OF vec ON files BEGIN SELECT RAISE(FAIL,'test'); END")
        self.server.worker = """import json,sys
print('{"ready":true}',flush=True)
for line in sys.stdin:
    print(json.dumps({'vectors':[[0]*384 for _ in json.loads(line)['texts']]}),flush=True)
"""
        status = self.server.start()
        self.assertEqual((status["neural_done"],status["vec_bytes"]), (0,0))

    def test_edited_copy_is_retained_and_undo_can_retry(self):
        self.assertEqual(self.server.apply("copy")["applied"], 1)
        dst = self.destination()
        dst.write_text("edited")
        result = self.server.undo()
        self.assertEqual((result["errors"],result["can_undo"]), (1,True))
        self.assertEqual(dst.read_text(), "edited")
        dst.write_text("before")
        self.assertEqual(self.server.undo()["restored"], 1)
        self.assertFalse(dst.exists())
        self.assertEqual(self.src.read_text(), "before")

    def test_move_restart_and_occupied_original_name(self):
        self.server.apply("move")
        dst = self.destination()
        self.server.stop()
        self.server.start()
        self.src.write_text("another file")
        self.assertEqual(self.server.undo()["errors"], 1)
        self.assertEqual(self.src.read_text(),"another file")
        self.src.unlink()
        self.assertEqual(self.server.undo()["errors"], 0)
        self.assertEqual(self.src.read_text(),"before")
        self.assertFalse(dst.exists())

    def test_restart_after_file_move_before_receipt(self):
        self.sql("CREATE TRIGGER fail_done BEFORE UPDATE OF phase ON organize_log WHEN NEW.phase='done' BEGIN SELECT RAISE(FAIL,'test'); END")
        self.assertEqual(self.server.apply("move")["errors"], 1)
        self.assertFalse(self.src.exists())
        self.assertEqual(self.sql("SELECT phase FROM organize_log"), [("published",)])
        self.server.stop()
        self.server.start()
        self.assertEqual(self.server.undo()["restored"], 1)
        self.assertEqual(self.src.read_text(),"before")

    def test_failed_publish_receipt(self):
        self.sql("CREATE TRIGGER fail_record BEFORE UPDATE OF phase ON organize_log WHEN NEW.phase='published' BEGIN SELECT RAISE(FAIL,'test'); END")
        self.assertEqual(self.server.apply("move")["errors"], 1)
        dst = self.destination()
        self.assertTrue(dst.exists())
        self.assertEqual(self.src.read_text(), "before")
        self.assertEqual(self.server.undo()["errors"],0)
        self.assertFalse(dst.exists())

    def test_journal_write_failure_preserves_original(self):
        self.sql("CREATE TRIGGER reject_log BEFORE INSERT ON organize_log BEGIN SELECT RAISE(FAIL,'test'); END")
        self.assertEqual(self.server.apply("move")["applied"],0)
        self.assertEqual(self.src.read_text(),"before")
        self.assertFalse(list((self.root / "_ЛЕС_Раскладка").rglob("notes.txt")))

    def test_switch_and_replay(self):
        previous = self.server.plan()
        other = self.base / "папка Б"
        other.mkdir()
        (other / "new.txt").write_text("new")
        self.server.request("/api/switch-root", {"path":str(other)}, 202)
        self.server.apply("move", previous, 409)
        self.server.root = other
        self.server.wait_ready()
        self.server.apply("move", previous, 409)
        self.assertTrue(self.src.exists())
        self.assertTrue((other / "new.txt").exists())
        plan = self.server.plan()
        self.server.apply("copy",plan)
        self.server.apply("copy",plan,409)

    def test_stale_plan_after_restart_and_reindex(self):
        previous = self.server.plan()
        self.server.stop()
        self.server.start()
        self.server.apply("move", previous, 409)
        plan = self.server.plan()
        self.server.request("/api/reindex",{},202)
        self.server.apply("move",plan,409)
        self.assertTrue(self.src.exists())

    def test_partial_undo_only_retries_conflicts(self):
        (self.root / "second.txt").write_text("second")
        self.server.stop()
        self.server.start()
        self.assertEqual(self.server.apply("copy")["applied"],2)
        dst = Path(self.sql("SELECT dst FROM organize_log WHERE src LIKE '%/second.txt'")[0][0])
        dst.write_text("changes")
        result = self.server.undo()
        self.assertEqual((result["errors"],result["restored"]),(1,1))
        self.assertEqual(self.sql("SELECT COUNT(*) FROM organize_log"), [(1,)])
        self.assertEqual(dst.read_text(), "changes")

    def test_scoped_history_and_legacy_journal(self):
        legacy = self.base / "undo.json"
        legacy.write_text('{"entries":[]}')
        self.assertTrue(self.server.plan()["legacy_journal"])
        self.assertTrue(self.server.apply("copy")["can_undo"])
        other = self.base / "empty"
        other.mkdir()
        self.server.request("/api/switch-root", {"path":str(other)}, 202)
        self.server.root = other
        self.server.wait_ready()
        self.assertFalse(self.server.plan()["can_undo"])
        self.assertEqual(legacy.read_text(), '{"entries":[]}')
        self.server.request("/api/switch-root", {"path":str(self.root)}, 202)
        self.server.root = self.root
        self.server.wait_ready()
        self.assertEqual(self.server.undo()["restored"], 1)

    def test_restart_after_restore_before_cleanup(self):
        self.server.apply("move")
        dst = self.destination()
        self.sql("CREATE TRIGGER pause_restore BEFORE UPDATE OF phase ON organize_log WHEN NEW.phase='restored' BEGIN SELECT RAISE(FAIL,'test'); END")
        self.assertEqual(self.server.undo()["errors"], 1)
        self.assertEqual(self.src.read_text(), "before")
        self.assertTrue(dst.exists())
        self.server.stop()
        self.sql("DROP TRIGGER pause_restore")
        self.server.start()
        self.assertEqual(self.server.undo()["restored"],1)
        self.assertFalse(dst.exists())
        self.assertEqual(self.src.read_text(), "before")
