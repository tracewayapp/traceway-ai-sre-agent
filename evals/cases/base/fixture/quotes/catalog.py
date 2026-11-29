"""Products the shop sells in bulk."""

from dataclasses import dataclass


@dataclass(frozen=True)
class Product:
    sku: str
    name: str
    unit_price_cents: int


_PRODUCTS = [
    Product("BOLT-M8", "M8 hex bolt", 45),
    Product("NUT-M8", "M8 hex nut", 12),
    Product("WASHER-M8", "M8 flat washer", 5),
    Product("BRACKET-L", "L bracket, steel", 320),
    Product("ANCHOR-10", "Wall anchor 10 mm", 78),
]

_BY_SKU = {product.sku: product for product in _PRODUCTS}


def all_products() -> list[Product]:
    return list(_PRODUCTS)


def find_product(sku: str) -> Product | None:
    """Return the product with this SKU, or None when the shop does not sell it."""
    return _BY_SKU.get(sku.strip().upper())
