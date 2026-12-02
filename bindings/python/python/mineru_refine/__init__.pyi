from __future__ import annotations

from typing import Any, Callable, Dict, List, Mapping, Optional, Protocol, Sequence, TypedDict

REFINE_LOGIC_VERSION: str
PROMPT_VERSION: str
CONFUSION_PROMPT_VERSION: str
GARBLED_PROMPT_VERSION: str
DEGRADE_VERSION: str
MODEL_ID: str

MineruItem = Dict[str, Any]

class ProviderConfig(TypedDict, total=False):
    provider: str
    model: str
    key: str
    baseUrl: str
    base_url: str

class ModelConfig(TypedDict, total=False):
    reasoning: ProviderConfig
    vision: ProviderConfig

class Progress(TypedDict):
    iterations: int
    maxIterations: int
    worklistRemaining: int
    inputSuspects: int

class TokenUsage(TypedDict):
    prompt: int
    completion: int

class RemovedSpan(TypedDict):
    itemId: str
    text: str
    reason: str

class DismissedSuspect(TypedDict, total=False):
    kind: str
    itemId: str
    reason: str
    detail: str
    evidence: str

class ConfusionFix(TypedDict):
    itemId: str
    field: str
    charOffset: int
    before: str
    after: str
    source: str
    note: str

class TableCellRewrite(TypedDict):
    itemId: str
    row: int
    col: int
    before: str
    after: str
    charStart: int
    charEnd: int

class ProvenanceEntry(TypedDict, total=False):
    itemId: str
    field: str
    charStart: int
    charEnd: int
    origin: str
    op: str
    confidence: float
    note: str

class RefineReport(TypedDict, total=False):
    iterations: int
    opCounts: Dict[str, int]
    dismissed: int
    dismissedSuspects: List[DismissedSuspect]
    removedSpans: List[RemovedSpan]
    violations: int
    tokenUsage: TokenUsage
    failOpen: bool
    failOpenReason: str
    confusionFixes: List[ConfusionFix]
    confusionRejected: int
    confusionObservations: List[str]
    tableRewrites: List[TableCellRewrite]
    tableRewriteRejected: int
    tableRewriteRejectedTableIds: List[str]
    tableDegraded: int

class RefineResult(TypedDict):
    items: List[MineruItem]
    provenance: List[ProvenanceEntry]
    report: RefineReport

class WorkItem(TypedDict):
    kind: str
    itemId: str
    evidence: str
    hasOp: bool

ChatCallback = Callable[[List[Dict[str, Any]], List[Dict[str, Any]]], Any]
ProgressCallback = Callable[[Progress], Any]

class VisionProtocol(Protocol):
    def judge_split_table(self, img_a: bytes, img_b: bytes) -> Any: ...
    def transcribe_table(self, img: bytes, cells_render: str) -> Any: ...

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
