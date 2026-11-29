"""HTTP routes of the quote service."""

import json
import logging
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

from opentelemetry.trace import SpanKind, Status, StatusCode

from quotes.catalog import all_products, find_product
from quotes.pricing import MAX_QUANTITY, build_quote
from quotes.telemetry import tracer

logger = logging.getLogger("quotes.server")


class HttpError(Exception):
    """A request the service answers with a 4xx status."""

    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status = status
        self.message = message


def handle_catalog(_params: dict) -> dict:
    return {
        "products": [
            {"sku": p.sku, "name": p.name, "unit_price_cents": p.unit_price_cents}
            for p in all_products()
        ]
    }


def handle_quote(params: dict) -> dict:
    sku = params.get("sku", "").strip()
    raw_quantity = params.get("quantity", "").strip()
    if not sku or not raw_quantity:
        raise HttpError(400, "sku and quantity are required")
    try:
        quantity = int(raw_quantity)
    except ValueError:
        raise HttpError(400, "quantity must be a whole number") from None
    if quantity < 1 or quantity > MAX_QUANTITY:
        raise HttpError(400, f"quantity must be between 1 and {MAX_QUANTITY}")

    product = find_product(sku)
    if product is None:
        raise HttpError(404, f"unknown sku {sku}")

    logger.info("pricing quote sku=%s quantity=%d", product.sku, quantity)
    quote = build_quote(product, quantity)
    logger.info(
        "quote ready sku=%s quantity=%d total_cents=%d",
        product.sku,
        quantity,
        quote["total_cents"],
    )
    return quote


ROUTES = {
    "/catalog": handle_catalog,
    "/quote": handle_quote,
}


class QuoteRequestHandler(BaseHTTPRequestHandler):
    server_version = "quote-service"

    def do_GET(self):  # noqa: N802 (name required by http.server)
        url = urlsplit(self.path)
        params = {key: values[-1] for key, values in parse_qs(url.query).items()}
        handler = ROUTES.get(url.path)
        route = url.path if handler else "/*"

        with tracer.start_as_current_span(
            f"GET {route}",
            kind=SpanKind.SERVER,
            record_exception=False,
            set_status_on_exception=False,
            attributes={
                "http.request.method": "GET",
                "http.route": route,
                "url.path": url.path,
                "url.query": url.query,
            },
        ) as span:
            try:
                if handler is None:
                    raise HttpError(404, "not found")
                status, body = 200, handler(params)
            except HttpError as error:
                status, body = error.status, {"error": error.message}
                logger.warning("GET %s rejected: %d %s", self.path, status, error.message)
            except Exception as error:
                status, body = 500, {"error": "internal server error"}
                span.record_exception(error)
                span.set_status(Status(StatusCode.ERROR, type(error).__name__))
                logger.exception("GET %s failed", self.path)
            span.set_attribute("http.response.status_code", status)
            self._send_json(status, body)

    def _send_json(self, status: int, body: dict) -> None:
        payload = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format, *args):  # noqa: A002 (signature of the base class)
        logger.debug("%s %s", self.address_string(), format % args)


def make_server(host: str, port: int) -> ThreadingHTTPServer:
    return ThreadingHTTPServer((host, port), QuoteRequestHandler)
