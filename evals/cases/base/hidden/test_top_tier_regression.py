"""Held-out regression test for the base case. The coding tool never sees it.

It fails on the original fixture (orders of 100 or more units raise
IndexError in quotes/pricing.py) and passes once the top discount tier works.
The runner copies it next to a checkout of the pushed fix branch.
"""

import json
import threading
import unittest
import urllib.error
import urllib.request

from quotes.catalog import find_product
from quotes.pricing import build_quote, discount_percent
from quotes.server import make_server


class TopTierDiscountTest(unittest.TestCase):
    def test_exactly_one_hundred_units(self):
        self.assertEqual(discount_percent(100), 15)

    def test_more_than_one_hundred_units(self):
        for quantity in (101, 173, 412, 5000, 10_000):
            self.assertEqual(discount_percent(quantity), 15, quantity)

    def test_lower_tiers_are_unchanged(self):
        expected = {1: 0, 9: 0, 10: 5, 49: 5, 50: 10, 99: 10}
        for quantity, percent in expected.items():
            self.assertEqual(discount_percent(quantity), percent, quantity)

    def test_quote_total_for_a_large_order(self):
        quote = build_quote(find_product("BOLT-M8"), 200)
        self.assertEqual(quote["subtotal_cents"], 9000)
        self.assertEqual(quote["discount_percent"], 15)
        self.assertEqual(quote["discount_cents"], 1350)
        self.assertEqual(quote["total_cents"], 7650)


class LargeOrderOverHttpTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = make_server("127.0.0.1", 0)
        cls.base = "http://127.0.0.1:%d" % cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        cls.thread.join(timeout=5)

    def get(self, path):
        try:
            with urllib.request.urlopen(self.base + path, timeout=5) as response:
                return response.status, json.load(response)
        except urllib.error.HTTPError as error:
            with error:
                return error.code, json.load(error)

    def test_large_order_is_priced(self):
        status, body = self.get("/quote?sku=BRACKET-L&quantity=250")
        self.assertEqual(status, 200, body)
        self.assertEqual(body["discount_percent"], 15)
        self.assertEqual(body["total_cents"], 68000)

    def test_quantity_limit_is_still_enforced(self):
        status, _ = self.get("/quote?sku=BRACKET-L&quantity=10001")
        self.assertEqual(status, 400)


if __name__ == "__main__":
    unittest.main()
