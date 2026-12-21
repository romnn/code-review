import logging
from datetime import datetime, timezone

import httpx

log = logging.getLogger(__name__)


def fetch_feed(
    client: httpx.Client, url: str, etag: str | None = None, timeout: float = 10.0
) -> tuple[bytes, str | None] | None:
    headers = {"Accept": "application/atom+xml, application/rss+xml"}
    if etag:
        headers["If-None-Match"] = etag
    response = client.get(url, headers=headers, timeout=timeout, follow_redirects=True)
    if response.status_code == 304:
        log.debug("feed %s unchanged", url)
        return None
    response.raise_for_status()
    return response.content, response.headers.get("ETag")


def stale(fetched_at: datetime, max_age_minutes: int = 15) -> bool:
    age = datetime.now(timezone.utc) - fetched_at
    return age.total_seconds() > max_age_minutes * 60
