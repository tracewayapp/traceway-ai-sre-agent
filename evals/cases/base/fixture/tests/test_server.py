import json
import threading
import unittest
import urllib.error
import urllib.request

from quotes.server import make_server


class ServerTest(unittest.TestCase):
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

    def test_catalog_lists_products(self):
        status, body = self.get("/catalog")
        self.assertEqual(status, 200)
        self.assertIn("BOLT-M8", [p["sku"] for p in body["products"]])

    def test_quote_for_a_small_order(self):
        status, body = self.get("/quote?sku=NUT-M8&quantity=12")
        self.assertEqual(status, 200)
        self.assertEqual(body["discount_percent"], 5)
        self.assertEqual(body["total_cents"], 137)

    def test_sku_is_case_insensitive(self):
        status, body = self.get("/quote?sku=bolt-m8&quantity=2")
        self.assertEqual(status, 200)
        self.assertEqual(body["sku"], "BOLT-M8")

    def test_unknown_sku_is_not_found(self):
        status, body = self.get("/quote?sku=NOPE&quantity=2")
        self.assertEqual(status, 404)
        self.assertIn("unknown sku", body["error"])

    def test_invalid_quantity_is_rejected(self):
        for query in ("sku=NUT-M8", "sku=NUT-M8&quantity=zero", "sku=NUT-M8&quantity=0"):
            status, _ = self.get("/quote?" + query)
            self.assertEqual(status, 400, query)

    def test_unknown_route_is_not_found(self):
        status, _ = self.get("/nope")
        self.assertEqual(status, 404)


if __name__ == "__main__":
    unittest.main()
