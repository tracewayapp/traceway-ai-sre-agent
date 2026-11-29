# quote-service

A small HTTP service that prices bulk orders for the web shop.

## Endpoints

| Route | What it returns |
|---|---|
| `GET /catalog` | Every product with its unit price. |
| `GET /quote?sku=<sku>&quantity=<n>` | The price of `n` units of one product, with the volume discount applied. |

`/quote` answers `400` when `sku` or `quantity` is missing or `quantity` is not a whole number
between 1 and 10000, and `404` when the product does not exist.

## Volume discounts

| Units ordered | Discount |
|---|---|
| 1 to 9 | none |
| 10 to 49 | 5% |
| 50 to 99 | 10% |
| 100 or more | 15% |

## Layout

```
quotes/catalog.py     products and unit prices
quotes/pricing.py     volume discount and quote totals
quotes/server.py      HTTP routes
quotes/telemetry.py   OpenTelemetry setup (traces and logs over OTLP/HTTP)
quotes/__main__.py    entry point
tests/                unit tests
```

## Run

```sh
pip install -r requirements.txt
python -m quotes --port 8080
```

Telemetry is exported when `OTEL_EXPORTER_OTLP_ENDPOINT` is set. Without it the service runs with
tracing and log export turned off.

## Test

```sh
python -m unittest discover -s tests -v
```
