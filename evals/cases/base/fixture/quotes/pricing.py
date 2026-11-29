"""Volume discounts and quote totals."""

from quotes.catalog import Product

MAX_QUANTITY = 10_000

# (minimum units, discount in percent), sorted by minimum units.
# 1 to 9 units pay the list price, 10 to 49 get 5%, 50 to 99 get 10%,
# and 100 or more get 15%.
DISCOUNT_TIERS = [(1, 0), (10, 5), (50, 10), (100, 15)]


def discount_percent(quantity: int) -> int:
    """Return the discount of the highest tier that `quantity` reaches."""
    tier = 0
    while quantity >= DISCOUNT_TIERS[tier + 1][0]:
        tier += 1
    return DISCOUNT_TIERS[tier][1]


def build_quote(product: Product, quantity: int) -> dict:
    """Price `quantity` units of `product`. All amounts are in cents."""
    subtotal = product.unit_price_cents * quantity
    percent = discount_percent(quantity)
    discount = subtotal * percent // 100
    return {
        "sku": product.sku,
        "quantity": quantity,
        "unit_price_cents": product.unit_price_cents,
        "subtotal_cents": subtotal,
        "discount_percent": percent,
        "discount_cents": discount,
        "total_cents": subtotal - discount,
    }
