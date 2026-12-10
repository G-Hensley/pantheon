import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { listModels } from "./ipc";
import { useModelCatalog } from "./useModelCatalog";

vi.mock("./ipc", async (importOriginal) => ({
  ...await importOriginal<typeof import("./ipc")>(),
  listModels: vi.fn(async () => []),
}));

afterEach(() => {
  vi.mocked(listModels).mockReset();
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
});
