
from __future__ import annotations

import enum


class NoticeLifecycle(enum.Enum):
    QUEUED = "queued"
    SENT = "sent"
    CONSUMED = "consumed"
    WITHDRAWN = "withdrawn"
