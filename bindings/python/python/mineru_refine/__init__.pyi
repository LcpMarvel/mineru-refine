from __future__ import annotations

from typing import Any, List, Mapping, Optional, Sequence

from ._types import (
    ChatCallback as ChatCallback,
    ConfusionFix as ConfusionFix,
    DismissedSuspect as DismissedSuspect,
    MineruItem as MineruItem,
    ModelConfig as ModelConfig,
    Progress as Progress,
    ProgressCallback as ProgressCallback,
    ProvenanceEntry as ProvenanceEntry,
    ProviderConfig as ProviderConfig,
    RefineReport as RefineReport,
    RefineResult as RefineResult,
    RemovedSpan as RemovedSpan,
    TableCellRewrite as TableCellRewrite,
    TokenUsage as TokenUsage,
    VisionProtocol as VisionProtocol,
    WorkItem as WorkItem,
)

REFINE_LOGIC_VERSION: str
PROMPT_VERSION: str
CONFUSION_PROMPT_VERSION: str
GARBLED_PROMPT_VERSION: str
DEGRADE_VERSION: str
MODEL_ID: str

def refine(
    items: Sequence[Mapping[str, Any]],
    *,
    sha256: Optional[str] = None,
    max_iterations: Optional[int] = None,
    concurrency: Optional[int] = None,
    image_dir: Optional[str] = None,
    fix_ocr_confusion: bool = False,
    extra_confusion_pairs: Optional[Sequence[str]] = None,
    rewrite_garbled_tables: bool = False,
    degrade_garbled_tables: bool = False,
    model_config: Optional[Mapping[str, Any]] = None,
    chat: Optional[ChatCallback] = None,
    vision: Optional[Any] = None,
    progress: Optional[ProgressCallback] = None,
) -> RefineResult: ...

def render_markdown(items: Sequence[Mapping[str, Any]]) -> str: ...

def detect_suspects(items: Sequence[Mapping[str, Any]]) -> List[WorkItem]: ...

def clear_refine_cache() -> None: ...
