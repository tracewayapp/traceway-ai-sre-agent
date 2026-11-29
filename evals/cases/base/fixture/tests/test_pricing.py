import unittest

from quotes.catalog import find_product
from quotes.pricing import build_quote, discount_percent


class DiscountPercentTest(unittest.TestCase):
    def test_small_orders_pay_list_price(self):
        self.assertEqual(discount_percent(1), 0)
        self.assertEqual(discount_percent(9), 0)

    def test_ten_units_get_five_percent(self):
        self.assertEqual(discount_percent(10), 5)
        self.assertEqual(discount_percent(49), 5)

    def test_fifty_units_get_ten_percent(self):
        self.assertEqual(discount_percent(50), 10)
        self.assertEqual(discount_percent(75), 10)


class BuildQuoteTest(unittest.TestCase):
    def test_quote_without_discount(self):
        quote = build_quote(find_product("BOLT-M8"), 4)
        self.assertEqual(quote["subtotal_cents"], 180)
        self.assertEqual(quote["discount_cents"], 0)
        self.assertEqual(quote["total_cents"], 180)

    def test_quote_with_discount(self):
        quote = build_quote(find_product("BRACKET-L"), 20)
        self.assertEqual(quote["subtotal_cents"], 6400)
        self.assertEqual(quote["discount_percent"], 5)
        self.assertEqual(quote["discount_cents"], 320)
        self.assertEqual(quote["total_cents"], 6080)


if __name__ == "__main__":
    unittest.main()
