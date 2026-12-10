import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { listClaudeModels, listModels } from "./ipc";
import { useModelCatalog } from "./useModelCatalog";

vi.mock("./ipc", async (importOriginal) => ({
  ...await importOriginal<typeof import("./ipc")>(),
  listModels: vi.fn(async () => []),
  listClaudeModels: vi.fn(async () => []),
}));

afterEach(() => {
  vi.mocked(listModels).mockReset();
  vi.mocked(listClaudeModels).mockReset();
  vi.mocked(listClaudeModels).mockResolvedValue([]);
});

describe("useModelCatalog", () => {
  // The launcher's button is disabled while loading, so this calls refresh
  // directly: the hook itself must drop a refresh that overlaps a fetch.
  it("ignores a refresh while a fetch is in flight and accepts one after", async () => {
    const pending: Array<(ids: string[]) => void> = [];
    vi.mocked(listModels).mockImplementation(
      () => new Promise<string[]>((resolve) => { pending.push(resolve); }),
    );
    const { result } = renderHook(useModelCatalog);
    expect(listModels).toHaveBeenCalledTimes(2);
    expect(result.current.loading).toBe(true);

    act(() => result.current.refresh());
    expect(listModels).toHaveBeenCalledTimes(2);

    await act(async () => pending.splice(0).forEach((resolve) => resolve(["model-a"])));
    expect(result.current.loading).toBe(false);
    expect(result.current.catalog.codex?.models).toEqual(["model-a"]);

    act(() => result.current.refresh());
    expect(listModels).toHaveBeenCalledTimes(4);
    expect(vi.mocked(listModels).mock.calls.slice(2)).toEqual([["codex"], ["opencode"]]);
  });

  it("stores claude's aliases with the names they resolve to", async () => {
    vi.mocked(listModels).mockResolvedValue([]);
    vi.mocked(listClaudeModels).mockResolvedValue([
      { alias: "opus", name: "Opus 5.5" },
      { alias: "fable", name: "Fable 5.2" },
    ]);
    const { result } = renderHook(useModelCatalog);
    await act(async () => {});
    expect(result.current.catalog.claude).toEqual({
      models: ["opus", "fable"],
      labels: { opus: "Opus 5.5", fable: "Fable 5.2" },
      loading: false,
    });
  });

  it("leaves claude out, with no error, when its catalog is empty or fails", async () => {
    vi.mocked(listModels).mockResolvedValue([]);
    vi.mocked(listClaudeModels).mockResolvedValue([]);
    const { result } = renderHook(useModelCatalog);
    await act(async () => {});
    expect(result.current.catalog.claude).toBeUndefined();

    // A failed refresh keeps what an earlier one found, and still lets the
    // next refresh run.
    vi.mocked(listClaudeModels).mockResolvedValue([{ alias: "opus", name: "Opus 5.5" }]);
    await act(async () => result.current.refresh());
    expect(result.current.catalog.claude?.models).toEqual(["opus"]);
    vi.mocked(listClaudeModels).mockRejectedValue("unreadable");
    await act(async () => result.current.refresh());
    expect(result.current.catalog.claude?.models).toEqual(["opus"]);
    expect(result.current.catalog.claude?.error).toBeUndefined();
    expect(result.current.loading).toBe(false);
    vi.mocked(listModels).mockClear();
    await act(async () => result.current.refresh());
    expect(listModels).toHaveBeenCalledTimes(2);
  });
});
