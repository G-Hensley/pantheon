import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { ConductorBar } from "./ConductorBar";
import { type ConductorTask, type DispatchCapacity, type SessionType } from "../lib/ipc";

const CLAUDE: SessionType = {
  id: "claude",
  label: "Claude Code",
  program: "claude",
  args: [],
  color: "#e0af68",
};

function baseProps(overrides: Partial<Parameters<typeof ConductorBar>[0]> = {}) {
  return {
    conductor: "sess-1",
    tasks: [] as ConductorTask[],
    halted: false,
    onDemote: vi.fn(),
    onHaltChange: vi.fn(),
    onOpenDispatch: vi.fn(),
    onOpenTasks: vi.fn(),
    panes: [{ id: "sess-2", type: CLAUDE, status: "running" }],
    capacity: null as DispatchCapacity | null,
    ...overrides,
  };
}

describe("<ConductorBar> dispatch capacity", () => {
  it("shows in-flight, limit and free once the backend snapshot has been read", () => {
    render(<ConductorBar {...baseProps({ capacity: { in_flight: 12, limit: 40, free: 28 } })} />);
    expect(screen.getByText("12/40 tasks in flight · 28 free")).toBeInTheDocument();
  });

  it("reports capacity as unknown rather than guessing before the first snapshot arrives", () => {
    render(<ConductorBar {...baseProps({ capacity: null })} />);
    expect(screen.getByText("dispatch capacity unknown")).toBeInTheDocument();
  });

  it("no longer shows the old lifetime dispatched count", () => {
    // Regression lock: tasks.length is a lifetime count, not how much room
    // is left, so this string must not come back.
    const tasks = Array.from({ length: 5 }, (_, i) => ({
      id: `t${i}`,
      from: "conductor",
      target: `sess-${i}`,
      task: `task ${i}`,
      status: "pending",
      result: "",
      ts_ms: i,
      done_ms: null,
      reviewer: "",
      findings: "",
      exchanges: [],
    }));
    render(
      <ConductorBar {...baseProps({ tasks, capacity: { in_flight: 5, limit: 40, free: 35 } })} />,
    );
    expect(screen.queryByText(/dispatched$/)).toBeNull();
    expect(screen.getByText("5 pending")).toBeInTheDocument();
  });

  it("marks capacity full once no slot is free", () => {
    render(<ConductorBar {...baseProps({ capacity: { in_flight: 40, limit: 40, free: 0 } })} />);
    expect(screen.getByText("40/40 tasks in flight · 0 free")).toHaveClass("full");
  });

  it("shows the backend's own free count when more than the limit is in flight", () => {
    // A rejected review reopens a task without an admission, so in_flight
    // can pass limit. The bar must not compute limit - in_flight itself.
    render(<ConductorBar {...baseProps({ capacity: { in_flight: 41, limit: 40, free: 0 } })} />);
    expect(screen.getByText("41/40 tasks in flight · 0 free")).toHaveClass("full");
  });

  it("is not marked full while a slot is free", () => {
    render(<ConductorBar {...baseProps({ capacity: { in_flight: 39, limit: 40, free: 1 } })} />);
    expect(screen.getByText("39/40 tasks in flight · 1 free")).not.toHaveClass("full");
  });

  it("offers nothing to reset: capacity refills by itself as tasks finish", () => {
    render(<ConductorBar {...baseProps({ capacity: { in_flight: 40, limit: 40, free: 0 } })} />);
    expect(screen.queryByRole("button", { name: /reset/i })).toBeNull();
    expect(screen.getByRole("button", { name: "Stop" })).toBeInTheDocument();
  });
});

describe("<ConductorBar> fleet attention", () => {
  const pending: ConductorTask = { id: "task-1", from: "sess-1", target: "sess-2",
    task: "Inspect parser", status: "pending", result: "", ts_ms: 0, done_ms: null,
    reviewer: "sess-3", findings: "", exchanges: [] };

  it.each([
    ["pending work", pending, false],
    ["ordinary review", { ...pending, status: "in_review" }, false],
    ["interrupted review", { ...pending, status: "in_review", recovery_reason: "App restarted" }, true],
    ["unavailable reviewer", { ...pending, status: "in_review", reviewer_gone: true }, true],
  ])("shows attention only when needed for %s", (_name, task, attention) => {
    const props = baseProps({ tasks: [task] });
    render(<ConductorBar {...props} />);
    const button = screen.getByRole("button", { name: "Tasks · 1" });
    if (attention) expect(button).toHaveClass("attention");
    else expect(button).not.toHaveClass("attention");
    fireEvent.click(button);
    expect(props.onOpenTasks).toHaveBeenCalledOnce();
  });

  it("clears quiet attention on fresh activity without changing the task", () => {
    const activity = { task_id: pending.id, actor: pending.target, state: "quiet", quiet_ms: 300000, waiting_on: null };
    const props = baseProps({ tasks: [pending] });
    const { rerender } = render(<ConductorBar {...props} activity={[activity]} />);
    expect(screen.getByRole("button", { name: "Tasks · 1" })).toHaveClass("attention");
    rerender(<ConductorBar {...props} activity={[{ ...activity, state: "pending", quiet_ms: 0 }]} />);
    expect(screen.getByRole("button", { name: "Tasks · 1" })).not.toHaveClass("attention");
    expect(pending.status).toBe("pending");
  });
});
