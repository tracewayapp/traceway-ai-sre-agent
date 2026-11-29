"""Entry point: python -m quotes --port 8080"""

import argparse
import logging
import signal
import sys

from quotes import __version__, telemetry
from quotes.server import make_server


def main() -> int:
    parser = argparse.ArgumentParser(prog="quotes", description="Bulk order quote service")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8080, help="0 picks a free port")
    args = parser.parse_args()

    logging.basicConfig(
        level=logging.INFO,
        stream=sys.stderr,
        format="%(asctime)s %(levelname)s %(name)s %(message)s",
    )
    exporting = telemetry.configure()
    server = make_server(args.host, args.port)

    def stop(_signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    host, port = server.server_address[:2]
    logging.getLogger("quotes").info(
        "quote-service %s started, telemetry export %s", __version__, "on" if exporting else "off"
    )
    print(f"listening on http://{host}:{port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        telemetry.shutdown()
    return 0


if __name__ == "__main__":
    sys.exit(main())
