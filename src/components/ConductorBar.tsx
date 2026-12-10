import { useMemo } from "react";
import { type ConductorTask, type DispatchCapacity, type TaskActivity } from "../lib/ipc";
import { groupTasks } from "../lib/tasks";

type ConductorBarProps = {
  conductor: string;
  tasks: ConductorTask[];
  activity?: TaskActivity[];
  halted: boolean;
  onDemote: () => void;
  onHaltChange: (halted: boolean) => void;
  onOpenDispatch: () => void;
  onOpenTasks: () => void;
  panes: { id: string; type: import("../lib/ipc").SessionType; status: string }[];
  // null until the backend snapshot has actually been read; see App.tsx.
  capacity: DispatchCapacity | null;
};

// Live view of what the conductor is doing, plus the global kill-switch.
// Every dispatch also lands visibly in its target's terminal — this bar is the
// at-a-glance version. The full picture (every open task, untruncated, with
// review/blocked state) lives behind the "Tasks" button in <TaskDrawer>; a
// five-pill feed used to try to fit that here and dropped a sixth task
// entirely (BACKLOG.md).
export function ConductorBar({
  conductor,
  tasks,
  activity = [],
  halted,
  onDemote,
  onHaltChange,
  onOpenDispatch,
  onOpenTasks,
  panes,
  capacity,
}: ConductorBarProps) {
  const availableTargets = useMemo(
    () => panes.filter((p) => p.status === "running" && p.id !== conductor && p.type.id !== "shell"),
    [panes, conductor]
  );

  const groups = useMemo(() => groupTasks(tasks), [tasks]);
  const pending = tasks.filter((t) => t.status === "pending").length;
  // Backend observations identify questions, interrupted reviews and quiet
  // tasks. Attention does not imply failure or a native CLI approval wait.
  const needsAttention = groups.open.some((t) => t.status === "blocked")
    || groups.review.some((t) => t.reviewer_gone || t.recovery_reason)
    || activity.some((a) => a.state === "quiet");
  const openCount = groups.open.length + groups.review.length;

  return (
    <div className="condbar" data-halted={halted}>
      <span className="cond-title">
        ⌁ Conductor <b>{conductor}</b>
      </span>
      <span className="cond-count">{pending} pending</span>
      <span
        className={"cond-capacity" + (capacity && capacity.free === 0 ? " full" : "")}
        title="Cap on dispatched tasks queued or running at once in this project. A slot frees by itself when a task finishes or is cancelled."
      >
        {capacity
          ? `${capacity.in_flight}/${capacity.limit} tasks in flight · ${capacity.free} free`
          : "dispatch capacity unknown"}
      </span>

      <button
        className={"ghost cond-tasks" + (needsAttention ? " attention" : "")}
        onClick={onOpenTasks}
        title="Open every task — pending, in review, rework, blocked, and recent (Ctrl+Shift+T)"
      >
        {needsAttention && <span className="cond-tasks-dot" aria-hidden="true" />}
        Tasks{openCount > 0 ? ` · ${openCount}` : ""}
      </button>

      <div className="spacer" />
      {availableTargets.length > 0 && (
        <button className="ghost" onClick={onOpenDispatch} title="Dispatch a task to an agent">
          Dispatch…
        </button>
      )}
      <button className="ghost" onClick={onDemote} title="Stop being the conductor">
        Demote
      </button>
      <button
        className={"stop" + (halted ? " on" : "")}
        onClick={() => onHaltChange(!halted)}
        title={halted ? "Resume dispatching" : "Halt all dispatch immediately"}
      >
        <svg viewBox="0 0 24 24" width="14" height="14" aria-hidden="true">
          <circle cx="12" cy="12" r="9.5" fill="none" stroke="currentColor" strokeWidth="2" />
          <rect x="8.5" y="8.5" width="7" height="7" rx="1.6" fill="currentColor" />
        </svg>
        {halted ? "Resume" : "Stop"}
      </button>
    </div>
  );
}
