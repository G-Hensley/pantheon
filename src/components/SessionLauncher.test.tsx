import { afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { ComponentProps } from "react";
import { SessionLauncher as Launcher } from "./SessionLauncher";
import { listClaudeModels, listModels } from "../lib/ipc";
import { useModelCatalog } from "../lib/useModelCatalog";

vi.mock("../lib/ipc", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/ipc")>(),
  listModels: vi.fn(async () => []),
  listClaudeModels: vi.fn(async () => []),
}));

function SessionLauncher(props: Omit<ComponentProps<typeof Launcher>, "modelCatalog">) {
  const modelCatalog = useModelCatalog();
  return <Launcher {...props} modelCatalog={modelCatalog} />;
}

// Route by program so the test also controls the concurrent request.
function mockListModelsFor(program: string, result: string[] | string) {
  vi.mocked(listModels).mockImplementation((p) => {
    if (p !== program) return Promise.resolve([]);
    return typeof result === "string"
      ? Promise.reject(result)
      : Promise.resolve(result);
  });
}

afterEach(() => {
  vi.mocked(listModels).mockReset();
  vi.mocked(listClaudeModels).mockReset();
  vi.mocked(listClaudeModels).mockResolvedValue([]);
});

describe("<SessionLauncher>", () => {
  it("passes the typed model to onPick when a CLI has a model flag", () => {
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const claudeItem = screen.getByText("Claude Code").closest(".launcher-item")!;
    const input = claudeItem.querySelector("input") as HTMLInputElement;
    expect(input).toBeTruthy();
    fireEvent.change(input, { target: { value: "openrouter/free" } });
    fireEvent.click(claudeItem);
    expect(onPick).toHaveBeenCalledWith(
      expect.objectContaining({ id: "claude" }),
      expect.anything(),
      "openrouter/free",
    );
  });

  it("ignores the number shortcuts while a model field has focus", () => {
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const claudeItem = screen.getByText("Claude Code").closest(".launcher-item")!;
    const input = claudeItem.querySelector("input") as HTMLInputElement;
    input.focus();
    // Typing "1" into a model id such as opus-4-1 is not a shortcut.
    fireEvent.keyDown(input, { key: "1" });
    expect(onPick).not.toHaveBeenCalled();
    // The shortcut still works from the launcher itself.
    fireEvent.keyDown(window, { key: "1" });
    expect(onPick).toHaveBeenCalledTimes(1);
  });

  it("refuses to pick opencode without a model and says why", () => {
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const item = screen
      .getByText("opencode", { selector: ".ll-label" })
      .closest(".launcher-item")!;
    const input = item.querySelector("input") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "  " } });
    fireEvent.click(item);
    expect(onPick).not.toHaveBeenCalled();
    expect(screen.getByRole("alert").textContent).toContain("needs a model");
    // The hotkey path goes through the same check.
    fireEvent.keyDown(window, { key: "4" });
    expect(onPick).not.toHaveBeenCalled();
    // With a model it launches, and the model is trimmed.
    fireEvent.change(input, { target: { value: " openrouter/free " } });
    fireEvent.click(item);
    expect(onPick).toHaveBeenCalledWith(
      expect.objectContaining({ id: "opencode" }),
      expect.anything(),
      "openrouter/free",
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("does not render a model input for a CLI without a model flag", () => {
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const shellItem = screen.getByText("Shell").closest(".launcher-item")!;
    expect(shellItem.querySelector("input")).toBeNull();
    fireEvent.click(shellItem);
    expect(onPick).toHaveBeenCalledWith(
      expect.objectContaining({ id: "shell" }),
      expect.anything(),
      undefined,
    );
  });

  it("renders the documented static options for claude", () => {
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const claudeItem = screen.getByText("Claude Code").closest(".launcher-item")!;
    const claudeSelect = claudeItem.querySelector("select") as HTMLSelectElement;
    expect(Array.from(claudeSelect.options).map((o) => o.textContent)).toEqual([
      "Fable",
      "Opus",
      "Sonnet",
      "Haiku",
      "Custom…",
    ]);
  });

  it("labels claude's aliases with the versions the catalog resolves them to", async () => {
    vi.mocked(listClaudeModels).mockResolvedValue([
      { alias: "opus", name: "Opus 5.5" },
      { alias: "fable", name: "Fable 5.2" },
      { alias: "haiku", name: "Haiku 5.5" },
    ]);
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const claudeItem = screen.getByText("Claude Code").closest<HTMLElement>(".launcher-item")!;
    const claudeSelect = claudeItem.querySelector("select") as HTMLSelectElement;
    await waitFor(() => {
      expect(Array.from(claudeSelect.options).map((o) => o.textContent)).toEqual([
        "Opus 5.5",
        "Fable 5.2",
        "Haiku 5.5",
        "Custom…",
      ]);
    });

    // The version is display only: the pane is launched with the alias, so
    // it follows the family to whatever is newest.
    fireEvent.change(claudeSelect, { target: { value: "haiku" } });
    fireEvent.click(claudeItem);
    expect(onPick).toHaveBeenCalledWith(
      expect.objectContaining({ id: "claude" }),
      expect.anything(),
      "haiku",
    );
  });

  it("moves a remembered claude alias the catalog omits to Custom with its text kept", async () => {
    localStorage.setItem("pantheon.model:claude", "sonnet");
    try {
      vi.mocked(listClaudeModels).mockResolvedValue([{ alias: "opus", name: "Opus 5.5" }]);
      const onPick = vi.fn();
      render(
        <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
      );
      const claudeItem = screen.getByText("Claude Code").closest<HTMLElement>(".launcher-item")!;
      const input = await within(claudeItem).findByRole<HTMLInputElement>("textbox", {
        name: "Claude Code custom model",
      });
      expect(input).toHaveValue("sonnet");
      fireEvent.click(claudeItem);
      expect(onPick).toHaveBeenCalledWith(
        expect.objectContaining({ id: "claude" }),
        expect.anything(),
        "sonnet",
      );
    } finally {
      localStorage.removeItem("pantheon.model:claude");
    }
  });

  it("keeps claude's built-in aliases when its catalog cannot be read", async () => {
    vi.mocked(listClaudeModels).mockRejectedValue("no catalog");
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const claudeItem = screen.getByText("Claude Code").closest<HTMLElement>(".launcher-item")!;
    await waitFor(() => expect(listClaudeModels).toHaveBeenCalled());
    await act(async () => {});
    const claudeSelect = claudeItem.querySelector("select") as HTMLSelectElement;
    expect(Array.from(claudeSelect.options).map((o) => o.textContent)).toEqual([
      "Fable",
      "Opus",
      "Sonnet",
      "Haiku",
      "Custom…",
    ]);
    expect(within(claudeItem).queryByRole("alert")).toBeNull();
  });

  it("keeps the Claude custom input mounted when typed text matches a listed alias", () => {
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const claudeItem = screen.getByText("Claude Code").closest<HTMLElement>(".launcher-item")!;
    const input = within(claudeItem).getByRole<HTMLInputElement>("textbox", {
      name: "Claude Code custom model",
    });

    fireEvent.change(input, { target: { value: "opus" } });

    expect(within(claudeItem).getByRole("textbox", {
      name: "Claude Code custom model",
    })).toBeInTheDocument();
    expect(input).toHaveValue("opus");
  });

  it("keeps the opencode custom input when a later fetch lists the typed id", async () => {
    let resolveOpencode: (ids: string[]) => void = () => {};
    vi.mocked(listModels).mockImplementation((p) =>
      p === "opencode"
        ? new Promise<string[]>((resolve) => { resolveOpencode = resolve; })
        : Promise.resolve([]),
    );
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const item = screen
      .getByText("opencode", { selector: ".ll-label" })
      .closest<HTMLElement>(".launcher-item")!;
    const input = within(item).getByRole<HTMLInputElement>("textbox");
    fireEvent.change(input, { target: { value: "openrouter/free" } });

    await act(async () => resolveOpencode(["openrouter/free"]));

    expect(within(item).getByRole("option", { name: "openrouter/free" })).toBeInTheDocument();
    expect(within(item).getByRole("textbox")).toHaveValue("openrouter/free");
  });

  it("moves a remembered opencode id out of Custom once a later fetch lists it", async () => {
    localStorage.setItem("pantheon.model:opencode", "openrouter/free");
    try {
      let resolveOpencode: (ids: string[]) => void = () => {};
      vi.mocked(listModels).mockImplementation((p) =>
        p === "opencode"
          ? new Promise<string[]>((resolve) => { resolveOpencode = resolve; })
          : Promise.resolve([]),
      );
      render(
        <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
      );
      const item = screen
        .getByText("opencode", { selector: ".ll-label" })
        .closest<HTMLElement>(".launcher-item")!;
      // Not listed yet, so the remembered id sits in the Custom input.
      expect(within(item).getByRole("textbox")).toHaveValue("openrouter/free");

      await act(async () => resolveOpencode(["other/model", "openrouter/free"]));

      // The operator has not touched the row, so it now shows the listed id
      // selected and the Custom input is gone.
      expect(within(item).getByRole<HTMLSelectElement>("combobox")).toHaveValue("openrouter/free");
      expect(within(item).queryByRole("textbox")).toBeNull();
    } finally {
      localStorage.removeItem("pantheon.model:opencode");
    }
  });

  it("shows Config default and Custom for codex before its model fetch resolves", () => {
    // codex is a dynamic CLI like opencode, but its leading options
    // ("Config default") must be there immediately, not only once the fetch
    // resolves, so the select is never empty while codex debug models runs.
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const codexItem = screen.getByText("Codex").closest(".launcher-item")!;
    const codexSelect = codexItem.querySelector("select") as HTMLSelectElement;
    expect(Array.from(codexSelect.options).map((o) => o.textContent)).toEqual([
      "Config default",
      "Custom…",
    ]);
    // Config default is the empty-value option, and nothing is remembered
    // yet, so it's preselected rather than falling to Custom.
    expect(codexSelect.value).toBe("");
    expect(codexItem.querySelector("input")).toBeNull();
  });

  it("populates the codex select from the mocked list_models result", async () => {
    mockListModelsFor("codex", ["model-first", "model-next"]);
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const codexItem = screen
      .getByText("Codex")
      .closest(".launcher-item") as HTMLElement;
    const codexCalls = vi
      .mocked(listModels)
      .mock.calls.filter(([program]) => program === "codex");
    expect(codexCalls).toHaveLength(1);

    const select = codexItem.querySelector("select") as HTMLSelectElement;
    await within(codexItem).findByRole("option", { name: "model-first" });
    expect(Array.from(select.options).map((o) => o.textContent)).toEqual([
      "Config default",
      "model-first",
      "model-next",
      "Custom…",
    ]);
    // Codex slugs have no "/", so they render as plain options, not grouped
    // under an <optgroup> the way opencode's ids are.
    expect(select.querySelector("optgroup")).toBeNull();
  });

  it("keeps a remembered Codex selection and shows the top catalog model", async () => {
    const [first, remembered] = ["model-first", "model-remembered"];
    localStorage.setItem("pantheon.model:codex", remembered);
    mockListModelsFor("codex", [first, remembered]);
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );

    const row = screen.getByText("Codex").closest(".launcher-item") as HTMLElement;
    await within(row).findByRole("option", { name: first });
    const select = within(row).getByRole<HTMLSelectElement>("combobox");
    await waitFor(() => expect(select).toHaveValue(remembered));
    expect(within(row).getByText(`Top catalog model: ${first}`)).toBeInTheDocument();
    fireEvent.click(screen.getByText("Codex"));
    expect(onPick).toHaveBeenCalledWith(expect.objectContaining({ id: "codex" }), true, remembered);
  });

  it("still shows Config default and Custom for codex when the model fetch fails", async () => {
    vi.mocked(listModels).mockImplementation(async (program) => {
      if (program === "codex") throw "codex debug models failed";
      return program === "opencode" ? ["openrouter/free"] : [];
    });
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const codexItem = screen
      .getByText("Codex")
      .closest(".launcher-item") as HTMLElement;
    const select = codexItem.querySelector("select") as HTMLSelectElement;
    // Present immediately, and still present once the rejection lands.
    expect(Array.from(select.options).map((o) => o.textContent)).toEqual([
      "Config default",
      "Custom…",
    ]);
    const alert = await within(codexItem).findByRole("alert");
    expect(alert.textContent).toBe("codex debug models failed");
    expect(Array.from(select.options).map((o) => o.textContent)).toEqual([
      "Config default",
      "Custom…",
    ]);
    expect(screen.getByRole("option", { name: "openrouter/free" })).toBeInTheDocument();
    fireEvent.change(select, { target: { value: select.options[1].value } });
    expect(within(codexItem).getByRole("textbox")).toBeInTheDocument();
  });

  it("clicking or editing the model controls does not launch the row", () => {
    // The row's label area is a <button onClick={pick}>, so a click that
    // opens the select, or lands on the custom input, must not bubble up
    // and launch the session before the operator has finished choosing.
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const codexItem = screen.getByText("Codex").closest(".launcher-item")!;
    const select = codexItem.querySelector("select") as HTMLSelectElement;

    fireEvent.click(select);
    expect(onPick).not.toHaveBeenCalled();

    const customValue = Array.from(select.options).find(
      (o) => o.textContent === "Custom…",
    )!.value;
    fireEvent.change(select, { target: { value: customValue } });
    expect(onPick).not.toHaveBeenCalled();

    const input = codexItem.querySelector("input") as HTMLInputElement;
    fireEvent.click(input);
    fireEvent.change(input, { target: { value: "model-custom" } });
    expect(onPick).not.toHaveBeenCalled();

    // An explicit click on the rest of the row still launches, with the
    // value picked while none of the above fired it.
    fireEvent.click(screen.getByText("Codex"));
    expect(onPick).toHaveBeenCalledWith(
      expect.objectContaining({ id: "codex" }),
      expect.anything(),
      "model-custom",
    );
  });

  it("choosing Custom reveals the text input", () => {
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const codexItem = screen.getByText("Codex").closest(".launcher-item")!;
    const codexSelect = codexItem.querySelector("select") as HTMLSelectElement;
    expect(codexItem.querySelector("input")).toBeNull();

    const customValue = Array.from(codexSelect.options).find(
      (o) => o.textContent === "Custom…",
    )!.value;
    fireEvent.change(codexSelect, { target: { value: customValue } });

    const input = codexItem.querySelector("input") as HTMLInputElement;
    expect(input).toBeTruthy();
    fireEvent.change(input, { target: { value: "model-local" } });
    expect(input).toHaveValue("model-local");
  });

  it("populates the opencode select from the mocked list_models result", async () => {
    mockListModelsFor("opencode", [
      "openrouter/free",
      "opencode/model-free",
      "model-local",
    ]);
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const item = screen
      .getByText("opencode", { selector: ".ll-label" })
      .closest(".launcher-item") as HTMLElement;
    const select = within(item).getByRole<HTMLSelectElement>("combobox");
    expect(Array.from(select.options).map((o) => o.textContent)).toEqual(["Custom…"]);
    expect(listModels).toHaveBeenCalledWith("opencode");

    await within(item).findByRole("option", { name: "openrouter/free" });
    const groups = Array.from(select.children).filter(
      (el): el is HTMLOptGroupElement => el.tagName === "OPTGROUP",
    );
    expect(groups.map((g) => g.label).sort()).toEqual(
      ["other", "opencode", "openrouter"].sort(),
    );
    const allIds = groups.flatMap((g) =>
      Array.from(g.children).map((o) => (o as HTMLOptionElement).value),
    );
    expect(allIds.sort()).toEqual(
      ["openrouter/free", "opencode/model-free", "model-local"].sort(),
    );
  });

  it("offers agy its own default, then the models agy lists, and launches on the chosen one", async () => {
    mockListModelsFor("agy", ["gemini-4-neon-high", "claude-opus-5-5-low"]);
    const onPick = vi.fn();
    render(
      <SessionLauncher onPick={onPick} onClose={() => {}} project={null} />,
    );
    const item = screen.getByText("Antigravity").closest(".launcher-item") as HTMLElement;
    const select = within(item).getByRole<HTMLSelectElement>("combobox");
    // Present before the fetch resolves, and preselected: agy runs without a
    // model, on whichever one its own settings name.
    expect(Array.from(select.options).map((o) => o.textContent)).toEqual([
      "agy default",
      "Custom…",
    ]);
    expect(select.value).toBe("");
    expect(listModels).toHaveBeenCalledWith("agy");

    await within(item).findByRole("option", { name: "gemini-4-neon-high" });
    expect(Array.from(select.options).map((o) => o.textContent)).toEqual([
      "agy default",
      "gemini-4-neon-high",
      "claude-opus-5-5-low",
      "Custom…",
    ]);
    fireEvent.change(select, { target: { value: "claude-opus-5-5-low" } });
    fireEvent.click(screen.getByText("Antigravity"));
    expect(onPick).toHaveBeenCalledWith(
      expect.objectContaining({ id: "agy", program: "agy", modelFlag: "--model" }),
      expect.anything(),
      "claude-opus-5-5-low",
    );
  });

  it("disables Refresh models while a fetch is pending and re-enables it after", async () => {
    const pending: Array<(ids: string[]) => void> = [];
    vi.mocked(listModels).mockImplementation(
      () => new Promise<string[]>((resolve) => { pending.push(resolve); }),
    );
    render(
      <SessionLauncher onPick={vi.fn()} onClose={() => {}} project={null} />,
    );
    const button = screen.getByRole("button", { name: "Refresh models" });

    expect(button).toBeDisabled();
    fireEvent.click(button);
    expect(listModels).toHaveBeenCalledTimes(3);

    await act(async () => pending.splice(0).forEach((resolve) => resolve([])));
    expect(button).toBeEnabled();
    fireEvent.click(button);
    expect(listModels).toHaveBeenCalledTimes(6);
    expect(button).toBeDisabled();
  });
});
