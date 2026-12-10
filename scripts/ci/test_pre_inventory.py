"""Synthetic PRE listings and direct app responses for the pure projection."""

from dataclasses import replace
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    from pre_inventory import (APPLICATIONS_PER_PAGE, CONTAINER_APPLICATIONS, MAX_APPLICATION_PAGES,
                               MAX_PAGE_TOKEN_LENGTH, MAX_ROWS, normalize_inventory, read_provider_listing)
    from pre_target import Resource, Target, TargetError

TARGET = Target("pre-fixture-inventory", 42, 1_800_000_000, "0473/0465")
APP_ID = "12345678-1234-4234-8234-123456789abc"
OTHER_ID = "87654321-4321-4321-8321-cba987654321"
WORKER = {"id": TARGET.worker_name}
APP = {"name": TARGET.container_name, "id": APP_ID}

def listing(*rows):
    return {"rows": list(rows), "total_count": len(rows), "complete": True}

def detail(active, assigned):
    return APP | {"health": {"instances": {"active": active, "assigned": assigned}}}

class PreInventoryTests(unittest.TestCase):
    def project(self, **overrides):
        args = {"source_target": TARGET, "workers": listing(), "applications": listing()}
        return normalize_inventory(TARGET, **(args | overrides))

    def test_confirmed_absence_never_supplies_zero_counts(self):
        for pin in (None, APP_ID):
            with self.subTest(pin=pin):
                result = self.project(pinned_app_id=pin)
                self.assertIs(result.complete, True)
                self.assertEqual(result.target, TARGET)
                self.assertIsNone(result.worker)
                self.assertIsNone(result.container)
                self.assertIsNone(result.instance_count)
                self.assertIsNone(result.assigned_count)

    def test_exact_names_and_direct_counts(self):
        neighbor = replace(TARGET, run_id=43)
        workers = listing(WORKER, {"id": neighbor.worker_name}, {"id": TARGET.worker_name + "-shadow"})
        applications = listing(APP, {"name": neighbor.container_name, "id": OTHER_ID})
        for active, assigned in ((0, 0), (0, 1), (1, 0), (1, 2)):
            with self.subTest(active=active, assigned=assigned):
                result = self.project(workers=workers, applications=applications, pinned_app_id=APP_ID,
                                      app_detail=detail(active, assigned))
                self.assertIs(result.complete, True)
                self.assertEqual(result.worker, Resource(TARGET.worker_name, TARGET.worker_name))
                self.assertEqual(result.container, Resource(TARGET.container_name, APP_ID))
                self.assertEqual((result.instance_count, result.assigned_count), (active, assigned))

    def test_partial_truncated_and_unrecognized_listings_fail_closed(self):
        empty = listing()
        for invalid in (None, [], {"rows": []}, empty | {"complete": False}, empty | {"complete": 1},
                        empty | {"total_count": 1}, empty | {"total_count": False}, empty | {"rows": ()},
                        empty | {"next_page_token": "synthetic-cursor"},
                        listing(*({"id": f"test-{i}"} for i in range(MAX_ROWS + 1)))):
            for key in ("workers", "applications"):
                with self.subTest(listing=key), self.assertRaises(TargetError):
                    self.project(**{key: invalid})

    def test_cross_target_snapshots_and_app_identity_drift_fail_closed(self):
        for foreign in (replace(TARGET, scope="pre-fixture-foreign"), replace(TARGET, shape="0475/0465"),
                        replace(TARGET, run_id=43)):
            with self.subTest(source=foreign), self.assertRaisesRegex(TargetError, "wrong_pre_inventory_target"):
                self.project(source_target=foreign)
        for pin in (None, OTHER_ID):
            with self.subTest(pin=pin), self.assertRaises(TargetError):
                self.project(applications=listing(APP), pinned_app_id=pin, app_detail=detail(0, 0))
        for mismatch in ({"id": OTHER_ID}, {"name": TARGET.container_name + "-shadow"}):
            with self.subTest(mismatch=mismatch), self.assertRaisesRegex(TargetError, "wrong_pre_app_detail"):
                self.project(applications=listing(APP), pinned_app_id=APP_ID, app_detail=detail(0, 0) | mismatch)
        with self.assertRaisesRegex(TargetError, "inconsistent_pre_app_absence"):
            self.project(applications=listing(APP | {"name": "renamed-app"}), pinned_app_id=APP_ID)
        with self.assertRaisesRegex(TargetError, "inconsistent_pre_app_absence"):
            self.project(pinned_app_id=APP_ID, app_detail=detail(0, 0))

def provider_page(*apps, **info):
    return {"success": True, "errors": [], "messages": [], "result": list(apps),
            "result_info": {"per_page": APPLICATIONS_PER_PAGE} | info}

class PreProviderListingTests(unittest.TestCase):
    def read(self, read_page, *, source=TARGET, route=CONTAINER_APPLICATIONS):
        return read_provider_listing(TARGET, source, route=route, read_page=read_page)

    def test_cursor_listing_exposes_app_on_later_page(self):
        cursor = "synthetic+/="
        neighbor = {"name": replace(TARGET, run_id=43).container_name, "id": OTHER_ID}
        pages = iter([provider_page(neighbor, next_page_token=cursor),
                      provider_page(APP | {"configuration": {"image": "synthetic"}}, page_token=cursor)])
        requests = []

        def read_page(route, query):
            requests.append((route, query))
            return next(pages)

        apps = self.read(read_page)
        self.assertEqual(requests, [(CONTAINER_APPLICATIONS, {"per_page": APPLICATIONS_PER_PAGE}),
                                    (CONTAINER_APPLICATIONS, {"per_page": APPLICATIONS_PER_PAGE,
                                                              "page_token": cursor})])
        self.assertEqual(apps, listing(neighbor, APP))
        result = normalize_inventory(TARGET, TARGET, workers=listing(), applications=apps,
                                     pinned_app_id=APP_ID, app_detail=detail(1, 2))
        self.assertEqual(result.container, Resource(TARGET.container_name, APP_ID))
        self.assertEqual((result.instance_count, result.assigned_count), (1, 2))

    def test_consistency_and_progress_are_required_across_pages(self):
        for reason, second in (
            ("wrong_pre_listing_page", provider_page(APP)),
            ("wrong_pre_listing_page", provider_page(APP, page_token="another-page")),
            ("empty_pre_listing_page", provider_page(page_token="next")),
            ("invalid_pre_listing_cursor", provider_page(APP, page_token="next", next_page_token="next")),
            ("duplicate_pre_resource", provider_page(APP, page_token="next")),
            ("duplicate_pre_resource", provider_page(APP | {"id": OTHER_ID}, page_token="next")),
            ("duplicate_pre_resource", provider_page(APP | {"name": "other-app"}, page_token="next")),
        ):
            with self.subTest(second=second), self.assertRaisesRegex(TargetError, f"^{reason}$"):
                pages = iter([provider_page(APP, next_page_token="next"), second])
                self.read(lambda route, query: next(pages))
