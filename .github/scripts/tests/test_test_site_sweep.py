import datetime as dt, io, contextlib, json, unittest
from unittest.mock import patch
import staging_row_db as DB
import test_site_sweep as S

NOW = dt.datetime(2026, 12, 4, 15, 0, tzinfo=dt.timezone.utc)
def iso(h): return (NOW - dt.timedelta(hours=h)).strftime("%Y-%m-%dT%H:%M:%S.123456789Z")

class FakeCF:
    def __init__(self, scripts=(), d1=(), r2=(), domains=(), r2_full=(), kv=(), kv_seen=None, queues=(), hyperdrive=()):
        self.kv_marks = dict(kv_seen or {})
        self.data = {"workers/scripts": list(scripts), "d1/database": list(d1), "r2/buckets": list(r2),
                     "queues": list(queues), "storage/kv/namespaces": list(kv), "hyperdrive/configs": list(hyperdrive), "workers/domains": list(domains)}
        self.deleted, self.r2_full, self.a, self.t = [], set(r2_full), "acct", "tok"
        self.http = lambda *a, **k: (200, {})
    def get_all(self, path, key=None): return self.data[path]
    def kv_seen(self, ns_id, now):
        return self.kv_marks.setdefault(ns_id, now)
    def delete(self, path):
        self.deleted.append(path)
        if path.startswith("r2/buckets/") and path.split("/")[-1] in self.r2_full:
            return False, 409, {}
        return True, 200, {}

def run(cf, *args, prs=None):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        rc = S.main(["--project", "two-bot-next", *args], cf=cf, now=NOW, pr_lookup=lambda n: (prs or {}).get(n, "open"))
    return rc, out.getvalue()

class T(unittest.TestCase):
    def test_merged_pr_site_deleted_with_all_resources(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr42-api", "created_on": iso(1), "modified_on": iso(1)}],
                    d1=[{"name": "ts-two-bot-next-pr42-db", "uuid": "u1", "created_at": iso(1)}],
                    r2=[{"name": "ts-two-bot-next-pr42-files", "creation_date": iso(1)}])
        rc, out = run(cf, "--apply", prs={42: "merged"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-two-bot-next-pr42-api?force=true", "d1/database/u1", "r2/buckets/ts-two-bot-next-pr42-files"])
    def test_merged_pr_deletes_every_resource_type_in_order(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr6-api", "created_on": iso(1), "modified_on": iso(1)}],
                    d1=[{"name": "ts-two-bot-next-pr6-db", "uuid": "u6", "created_at": iso(1)}],
                    r2=[{"name": "ts-two-bot-next-pr6-files", "creation_date": iso(1)}],
                    queues=[{"queue_name": "ts-two-bot-next-pr6-jobs", "queue_id": "q6", "created_on": iso(1), "modified_on": iso(1)},
                            {"queue_name": "two-bot-next-jobs", "queue_id": "qreal", "created_on": iso(900)}],
                    kv=[{"title": "ts-two-bot-next-pr6-kv", "id": "k6"}],
                    hyperdrive=[{"name": "ts-two-bot-next-pr6-pg", "id": "h6", "created_on": iso(1)},
                                {"name": "two-bot-next-pg", "id": "hreal", "created_on": iso(900)}])
        rc, out = run(cf, "--apply", prs={6: "merged"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-two-bot-next-pr6-api?force=true", "queues/q6", "hyperdrive/configs/h6",
                                      "storage/kv/namespaces/k6", "d1/database/u6", "r2/buckets/ts-two-bot-next-pr6-files"])
    def test_queue_and_hyperdrive_only_site_deleted_when_old(self):
        cf = FakeCF(queues=[{"queue_name": "ts-two-bot-next-load-jobs", "queue_id": "q1", "created_on": iso(80), "modified_on": iso(80)}],
                    hyperdrive=[{"name": "ts-two-bot-next-load-pg", "id": "h1", "created_on": iso(80)}])
        run(cf, "--apply")
        self.assertEqual(cf.deleted, ["queues/q1", "hyperdrive/configs/h1"])
    def test_open_recent_pr_kept(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr7-api", "created_on": iso(2), "modified_on": iso(1)}])
        rc, out = run(cf, "--apply")
        self.assertEqual(cf.deleted, []); self.assertIn("keep", out)
    def test_idle_and_too_old_deleted(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-invite-api", "created_on": iso(30), "modified_on": iso(25)},
                             {"id": "ts-two-bot-next-pr9-api", "created_on": iso(80), "modified_on": iso(1)}])
        run(cf, "--apply")
        self.assertEqual(sorted(cf.deleted), ["workers/scripts/ts-two-bot-next-invite-api?force=true", "workers/scripts/ts-two-bot-next-pr9-api?force=true"])
    def test_dry_run_deletes_nothing(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr1-api", "created_on": iso(1), "modified_on": iso(1)}])
        rc, out = run(cf, prs={1: "closed"})
        self.assertEqual(cf.deleted, []); self.assertIn("would delete worker ts-two-bot-next-pr1-api", out)
    def test_other_projects_and_real_staging_untouched(self):
        cf = FakeCF(scripts=[{"id": "two-bot-next-staging", "created_on": iso(500), "modified_on": iso(500)},
                             {"id": "ts-nntune-pr1-api", "created_on": iso(500), "modified_on": iso(500)}])
        run(cf, "--apply"); self.assertEqual(cf.deleted, [])
    def test_custom_domain_on_test_site_is_red(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr3-api", "created_on": iso(1), "modified_on": iso(1)}],
                    domains=[{"id": "d1", "service": "ts-two-bot-next-pr3-api", "hostname": "x.pyr8zdl.com"}])
        rc, out = run(cf, "--apply")
        self.assertEqual(rc, 2); self.assertIn("workers/domains/d1", cf.deleted)
    def test_domain_inventory_failure_stops_before_deletion(self):
        calls = []
        cf = S.Cloudflare("t", "a", http=lambda method, *_: (calls.append(method) or 403, {}))
        with self.assertRaises(RuntimeError): run(cf, "--apply")
        self.assertEqual(calls, ["GET"])
    def test_full_bucket_is_pending_not_failure(self):
        cf = FakeCF(r2=[{"name": "ts-two-bot-next-pr5-files", "creation_date": iso(1)}], r2_full={"ts-two-bot-next-pr5-files"})
        rc, out = run(cf, "--apply", prs={5: "merged"})
        self.assertEqual(rc, 0); self.assertIn("pending r2", out)
    def test_only_limits_scope(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr1-api", "created_on": iso(1), "modified_on": iso(1)},
                             {"id": "ts-two-bot-next-pr2-api", "created_on": iso(1), "modified_on": iso(1)}])
        run(cf, "--apply", "--only", "ts-two-bot-next-pr1", prs={1: "closed", 2: "closed"})
        self.assertEqual(cf.deleted, ["workers/scripts/ts-two-bot-next-pr1-api?force=true"])

class KV(unittest.TestCase):
    def test_kv_only_site_marked_then_deleted_when_old(self):
        cf = FakeCF(kv=[{"title": "ts-two-bot-next-cache-kv", "id": "k1"}])
        rc, out = run(cf, "--apply")  # first sight: marker written, kept
        self.assertEqual(cf.deleted, []); self.assertIn("k1", cf.kv_marks)
        cf.kv_marks["k1"] = NOW - dt.timedelta(hours=73)
        run(cf, "--apply")
        self.assertEqual(cf.deleted, ["storage/kv/namespaces/k1"])
    def test_kv_of_merged_pr_deleted_with_worker(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr4-api", "created_on": iso(1), "modified_on": iso(1)}],
                    kv=[{"title": "ts-two-bot-next-pr4-kv", "id": "k4"}])
        run(cf, "--apply", prs={4: "merged"})
        self.assertEqual(cf.deleted, ["workers/scripts/ts-two-bot-next-pr4-api?force=true", "storage/kv/namespaces/k4"])
    def test_kv_of_other_project_untouched(self):
        cf = FakeCF(kv=[{"title": "two-bot-next-credentials", "id": "k9"}, {"title": "ts-nntunev2-pr1-kv", "id": "k8"}])
        run(cf, "--apply"); self.assertEqual(cf.deleted, []); self.assertEqual(cf.kv_marks, {})
    def test_real_kv_marker_roundtrip(self):
        store = {}
        def http(m, url, tok, body=None, ctype=None):
            if m == "PUT": store[url] = json.loads(body); return 200, {}
            return (200, store[url]) if url in store else (404, {})
        cf = S.Cloudflare("t", "a", http=http)
        first = cf.kv_seen("n1", NOW)
        self.assertEqual(cf.kv_seen("n1", NOW + dt.timedelta(hours=5)), first)

class KVErr(unittest.TestCase):
    def test_read_error_keeps_clock_and_bad_marker_rewritten(self):
        calls = []
        def http(m, url, tok, body=None, ctype=None):
            calls.append(m)
            return (503, {}) if m == "GET" else (200, {})
        self.assertIsNone(S.Cloudflare("t", "a", http=http).kv_seen("n", NOW)); self.assertEqual(calls, ["GET"])
        http2 = lambda m, url, tok, body=None, ctype=None: (200, {"raw": "junk"}) if m == "GET" else (200, {})
        self.assertEqual(S.Cloudflare("t", "a", http=http2).kv_seen("n", NOW), NOW)

class P(unittest.TestCase):
    def test_paging_follows_pages_and_cursor_and_stops_on_repeat(self):
        calls = []
        def http(m, url, tok, body=None, ctype=None):
            calls.append(url)
            if "r2/buckets" in url:
                if "cursor=c1" in url:
                    return 200, {"result": {"buckets": [{"name": "b2"}]}, "result_info": {}}
                return 200, {"result": {"buckets": [{"name": "b1"}]}, "result_info": {"cursor": "c1"}}
            n = int(url.split("page=")[1].split("&")[0])
            if "d1" in url:  # 150 dbs, no total_pages
                return 200, {"result": [{"name": f"d{i}"} for i in range((n-1)*100, min(n*100, 150))], "result_info": {"total_count": 150}}
            return 200, {"result": [{"id": "same"}] * 100}  # ignores paging
        cf = S.Cloudflare("t", "a", http=http)
        self.assertEqual(len(cf.get_all("d1/database")), 150)
        self.assertEqual([b["name"] for b in cf.get_all("r2/buckets")], ["b1", "b2"])
        self.assertEqual(len(cf.get_all("workers/scripts")), 100)
    def test_keys_never_merge(self):
        p = "ts-two-bot-next-"
        self.assertEqual(S.site_key("ts-two-bot-next-pr1abc-api", p), "ts-two-bot-next-pr1abc")
        self.assertNotEqual(S.site_key("ts-two-bot-next-loginflow-api", p), S.site_key("ts-two-bot-next-loginv2-api", p))
    def test_naive_timestamp_is_utc(self):
        self.assertIsNotNone(S.ts("2026-12-04T10:00:00").tzinfo)
    def test_only_ignores_unrelated_domain_breach(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr1-api", "created_on": iso(1), "modified_on": iso(1)}],
                    domains=[{"id": "d9", "service": "ts-two-bot-next-pr8-api", "hostname": "x.example.com"}])
        rc, out = run(cf, "--apply", "--only", "ts-two-bot-next-pr1", prs={1: "closed"})
        self.assertEqual(rc, 0); self.assertNotIn("workers/domains/d9", cf.deleted)

class RunnerDB(unittest.TestCase):
    def test_sweep_requires_expired_marker_and_control_owner(self):
        identity = "two_bot_row_control|two_bot_row_control"
        database = "ts-two-bot-next-s1-db"
        with patch.object(DB.time, "time", return_value=30000), patch.object(DB, "psql") as psql:
            psql.side_effect = [identity, "two_bot_row_control|two-bot-row:12:25000"]
            DB.sweep(database, {})
            self.assertEqual(psql.call_count, 2)
            psql.side_effect = [identity, "another_role|two-bot-row:12:1"]
            with self.assertRaises(ValueError):
                DB.sweep(database, {})
            self.assertEqual(psql.call_count, 4)
            psql.side_effect = [identity, "two_bot_row_control|two-bot-row:12:1", "", "0"]
            DB.sweep(database, {})
            self.assertEqual(psql.call_args_list[-2].args[1], f'DROP DATABASE "{database}" WITH (FORCE)')

if __name__ == "__main__":
    unittest.main()
