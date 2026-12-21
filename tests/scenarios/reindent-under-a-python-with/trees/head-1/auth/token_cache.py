import threading
import time


class TokenCache:
    """Access tokens by client, refreshed shortly before they expire."""

    MARGIN_SECONDS = 30

    def __init__(self, issue):
        self._issue = issue
        self._tokens = {}
        self._lock = threading.Lock()

    def get(self, client_id: str) -> str:
        with self._lock:
            token, expires_at = self._tokens.get(client_id, (None, 0.0))
            if token is None or expires_at - self.MARGIN_SECONDS < time.monotonic():
                token, lifetime = self._issue(client_id)
                expires_at = time.monotonic() + lifetime
                self._tokens[client_id] = (token, expires_at)
            return token
