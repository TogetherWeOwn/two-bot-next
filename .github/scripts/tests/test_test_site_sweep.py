import datetime as dt, io, contextlib, unittest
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
        rc, _out = run(cf, "--apply", prs={42: "merged"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, ["workers/scripts/ts-two-bot-next-pr42-api?force=true", "d1/database/u1", "r2/buckets/ts-two-bot-next-pr42-files"])
    def test_open_recent_pr_kept(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr7-api", "created_on": iso(2), "modified_on": iso(1)}])
        rc, out = run(cf, "--apply")
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, []); self.assertIn("keep", out)
    def test_dry_run_deletes_nothing(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr1-api", "created_on": iso(1), "modified_on": iso(1)}])
        rc, out = run(cf, prs={1: "closed"})
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, []); self.assertIn("would delete worker ts-two-bot-next-pr1-api", out)
    def test_other_projects_and_real_staging_untouched(self):
        cf = FakeCF(scripts=[{"id": "two-bot-next-staging", "created_on": iso(500), "modified_on": iso(500)},
                             {"id": "ts-nntune-pr1-api", "created_on": iso(500), "modified_on": iso(500)}])
        run(cf, "--apply"); self.assertEqual(cf.deleted, [])
    def test_domain_inventory_failure_stops_before_deletion(self):
        calls = []
        cf = S.Cloudflare("t", "a", http=lambda method, *_: (calls.append(method) or 403, {}))
        with self.assertRaises(RuntimeError): run(cf, "--apply")
        self.assertEqual(calls, ["GET"])
    def test_only_limits_scope(self):
        cf = FakeCF(scripts=[{"id": "ts-two-bot-next-pr1-api", "created_on": iso(1), "modified_on": iso(1)},
                             {"id": "ts-two-bot-next-pr2-api", "created_on": iso(1), "modified_on": iso(1)}])
        run(cf, "--apply", "--only", "ts-two-bot-next-pr1", prs={1: "closed", 2: "closed"})
        self.assertEqual(cf.deleted, ["workers/scripts/ts-two-bot-next-pr1-api?force=true"])

    def test_missing_cloudflare_field_gives_clear_runtime_error(self):
        cf = FakeCF(d1=[{"name": "ts-two-bot-next-pr42-db"}])
        with self.assertRaisesRegex(RuntimeError, "d1 database missing required field 'uuid'"):
            run(cf, "--apply", prs={42: "merged"})

        def make_http(payload: object):
            def _http(*_args: object, **_kwargs: object) -> tuple[int, object]:
                return 200, payload
            return _http

        empty_bodies: tuple[object, ...] = ({"result": []}, {"result": None}, {"result": {"buckets": []}}, {"result": {"buckets": None}})
        for empty_body in empty_bodies:
            cf_empty = S.Cloudflare("t", "a", http=make_http(empty_body))
            self.assertEqual(cf_empty.get_all("r2/buckets"), [])
        bad_bodies: tuple[object, ...] = ({"raw": "<html>bad"}, {}, {"success": True}, {"result": {"wrong": []}})
        for bad_body in bad_bodies:
            cf_bad = S.Cloudflare("t", "a", http=make_http(bad_body))
            with self.assertRaisesRegex(RuntimeError, "missing required field"):
                cf_bad.get_all("r2/buckets")

class KV(unittest.TestCase):
    def test_kv_only_site_marked_then_deleted_when_old(self):
        cf = FakeCF(kv=[{"title": "ts-two-bot-next-cache-kv", "id": "k1"}])
        rc, _out = run(cf, "--apply")  # first sight: marker written, kept
        self.assertEqual(rc, 0)
        self.assertEqual(cf.deleted, []); self.assertIn("k1", cf.kv_marks)
        cf.kv_marks["k1"] = NOW - dt.timedelta(hours=73)
        run(cf, "--apply")
        self.assertEqual(cf.deleted, ["storage/kv/namespaces/k1"])
    def test_kv_of_other_project_untouched(self):
        cf = FakeCF(kv=[{"title": "two-bot-next-credentials", "id": "k9"}, {"title": "ts-nntunev2-pr1-kv", "id": "k8"}])
        run(cf, "--apply"); self.assertEqual(cf.deleted, []); self.assertEqual(cf.kv_marks, {})


class P(unittest.TestCase):
    def test_keys_never_merge(self):
        p = "ts-two-bot-next-"
        self.assertEqual(S.site_key("ts-two-bot-next-pr1abc-api", p), "ts-two-bot-next-pr1abc")
        self.assertNotEqual(S.site_key("ts-two-bot-next-loginflow-api", p), S.site_key("ts-two-bot-next-loginv2-api", p))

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
