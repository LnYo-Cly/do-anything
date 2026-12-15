"""OSWorld / OSWorld 2.1 benchmark adapter and failure attribution flywheel for `da`.

This package uses the Python 3 standard library exclusively so it can run inside
minimal Ubuntu benchmark VMs and CI environments without third-party installs.
"""

from .agent import (
    DoAnythingHybridAgent,
    HybridAgentConfig,
    TaskRunSummary,
    task_artifact_dirname,
)
from .attribution import (
    AttributionReport,
    CANONICAL_BUCKETS,
    TaskAttribution,
    analyze_results_dir,
    case_slug,
    classify_task_failure,
    render_markdown_report,
)
from .routing import (
    APP_PLAYBOOKS,
    AppPlaybook,
    RouteTier,
    RoutingDecision,
    VerificationRecipe,
    extract_constraints,
    get_playbook,
    route_task,
)
from .transport import (
    CliCommandResult,
    CliRunner,
    DaMcpClient,
    DaProtocolError,
    DaSessionClient,
    DaTimeoutError,
    DaToolError,
    DaTransportError,
    InMemoryCliRunner,
    InMemoryMcpTransport,
    McpTransport,
    SubprocessCliRunner,
    SubprocessMcpTransport,
    ToolCallResult,
)

__all__ = [
    "APP_PLAYBOOKS",
    "AppPlaybook",
    "AttributionReport",
    "CANONICAL_BUCKETS",
    "CliCommandResult",
    "CliRunner",
    "DaMcpClient",
    "DaProtocolError",
    "DaSessionClient",
    "DaTimeoutError",
    "DaToolError",
    "DaTransportError",
    "DoAnythingHybridAgent",
    "HybridAgentConfig",
    "InMemoryCliRunner",
    "InMemoryMcpTransport",
    "McpTransport",
    "RouteTier",
    "RoutingDecision",
    "SubprocessCliRunner",
    "SubprocessMcpTransport",
    "TaskAttribution",
    "TaskRunSummary",
    "ToolCallResult",
    "VerificationRecipe",
    "analyze_results_dir",
    "case_slug",
    "classify_task_failure",
    "extract_constraints",
    "get_playbook",
    "render_markdown_report",
    "route_task",
    "task_artifact_dirname",
]
