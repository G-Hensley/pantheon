import { useEffect, useRef, useState } from "react";
import {
  initProjectRepo,
  projectIsRepo,
  SESSION_TYPES,
  type SessionType,
} from "../lib/ipc";
import { readStored, writeStored } from "../lib/storage";
import type { useModelCatalog, ModelCatalogEntry } from "../lib/useModelCatalog";

type ModelChoice = { value: string; label: string };

// Sentinel <option> value for "type your own id"; distinct from any real
// model id so a select's value can tell the two apart.
const CUSTOM_MODEL = "__custom__";

// The option set for the one CLI with no list command at all. claude's are
// model aliases, each of which Claude Code resolves to the newest model of
// that family, so no version is written here. When the catalog has claude's
// own list (read from Claude Code's cache, see `list_claude_models`) that
// list replaces this one and each label gains the version the alias resolves
// to today. codex, opencode and agy have no entry here: their options come
// from `list_models` (codex via `codex debug models`, opencode via
// `opencode models`, agy via `agy models`).
const STATIC_MODEL_OPTIONS: Record<string, ModelChoice[]> = {
  claude: [
    { value: "fable", label: "Fable" },
    { value: "opus", label: "Opus" },
    { value: "sonnet", label: "Sonnet" },
    { value: "haiku", label: "Haiku" },
  ],
};

// A static CLI's options: the catalog's list when it has one, otherwise the
// built-in set above.
function staticChoices(
  typeId: string,
  catalog: ModelCatalogEntry | undefined,
): ModelChoice[] | undefined {
  const builtIn = STATIC_MODEL_OPTIONS[typeId];
  if (!builtIn || !catalog?.models.length) return builtIn;
  return catalog.models.map((id) => ({ value: id, label: catalog.labels?.[id] ?? id }));
}

// Fixed options a dynamic CLI's select carries in addition to its fetched
// list, always present regardless of whether the fetch has finished or
// failed. codex's "Config default" (empty value, no -m flag) reproduces what
// an empty model already meant before this picker existed: Codex falls back
// to its own ~/.codex/config.toml, so this option must never depend on the
// fetch succeeding. agy's "agy default" is the same idea: no --model flag,
// so agy starts on whichever model its own settings name.
const DYNAMIC_LEADING_OPTIONS: Record<string, ModelChoice[]> = {
  codex: [{ value: "", label: "Config default" }],
  agy: [{ value: "", label: "agy default" }],
};

// Group opencode's model ids by provider prefix ("openrouter/free" ->
// "openrouter") for the select's <optgroup>s. An id with no "/" groups under
// "other" rather than being dropped.
function groupByProvider(ids: string[]): Array<[string, string[]]> {
  const groups = new Map<string, string[]>();
  for (const id of ids) {
    const slash = id.indexOf("/");
    const provider = slash === -1 ? "other" : id.slice(0, slash);
    const group = groups.get(provider);
    if (group) {
      group.push(id);
    } else {
      groups.set(provider, [id]);
    }
  }
  return [...groups.entries()];
}

// Each CLI picker combines its fixed choices with the app-level catalog.
// Custom mode stays active while the operator types, even when the text
// happens to equal one of the listed model ids.
function ModelPicker({
  type,
  value,
  onChange,
  missing,
  catalog,
}: {
  type: SessionType;
  value: string;
  onChange: (v: string) => void;
  missing: boolean;
  catalog: ModelCatalogEntry | undefined;
}) {
  const staticOptions = staticChoices(type.id, catalog);
  const leadingOptions = DYNAMIC_LEADING_OPTIONS[type.id];
  const fetchedIds = catalog?.models ?? [];
  const flatOptions = staticOptions ?? (leadingOptions && [
    ...leadingOptions,
    ...fetchedIds.map((id) => ({ value: id, label: id })),
  ]);
  const [customSelected, setCustomSelected] = useState(() => {
    if (staticOptions) return !staticOptions.some((option) => option.value === value);
    if (leadingOptions) return !leadingOptions.some((option) => option.value === value);
    return value !== "" && !fetchedIds.includes(value);
  });
  // Set once the operator picks or types, so a catalog that arrives later
  // never moves the row out from under them.
  const touched = useRef(false);
  // A remembered id the catalog had not listed at mount starts in Custom.
  // When the list arrives with it, show it selected instead.
  useEffect(() => {
    if (!touched.current && value !== "" && fetchedIds.includes(value)) {
      setCustomSelected(false);
    }
    // Re-check only when the list itself changes, not on every edit.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [catalog?.models]);
  const knownValue = flatOptions?.some((o) => o.value === value) ?? fetchedIds.includes(value);
  const customMode = customSelected || !knownValue;
  const topModel = fetchedIds[0];
  const selectedModel = value.trim();
  const showTopModel = type.id === "codex" && topModel && selectedModel && selectedModel !== topModel;

  return (
    // The row's whole label area is a <button onClick={pick}>, so without
    // this a click that opens the select, chooses an option, or focuses the
    // custom input would bubble up and launch the session before the
    // operator finished choosing a model.
    <span className="ll-model-field" onClick={(e) => e.stopPropagation()}>
      <select
        className="ll-model-select"
        aria-label={`${type.label} model`}
        aria-describedby={showTopModel ? "launcher-codex-top-model" : undefined}
        value={customMode ? CUSTOM_MODEL : value}
        onChange={(e) => {
          const v = e.target.value;
          touched.current = true;
          setCustomSelected(v === CUSTOM_MODEL);
          if (v !== CUSTOM_MODEL) onChange(v);
        }}
      >
        {flatOptions
          ? flatOptions.map((o) => (
              <option key={o.value} value={o.value}>
                {o.label}
              </option>
            ))
          : groupByProvider(fetchedIds).map(([provider, ids]) => (
              <optgroup key={provider} label={provider}>
                {ids.map((id) => (
                  <option key={id} value={id}>
                    {id}
                  </option>
                ))}
              </optgroup>
            ))}
        <option value={CUSTOM_MODEL}>Custom…</option>
      </select>
      {showTopModel && (
        <span className="ll-model-note" id="launcher-codex-top-model">
          Top catalog model: {topModel}
        </span>
      )}
      {catalog?.loading && (
        <span className="ll-model-note">Loading models…</span>
      )}
      {catalog?.error && (
        <span className="launcher-repo-error" role="alert">
          {catalog.error}
        </span>
      )}
      {customMode && (
        <input
          type="text"
          aria-label={`${type.label} custom model`}
          value={value}
          onChange={(e) => {
            // Typing keeps Custom open even once the text is a listed id.
            touched.current = true;
            setCustomSelected(true);
            onChange(e.target.value);
          }}
          className="ll-model-input"
          placeholder={type.modelRequired ? "model required" : undefined}
        />
      )}
      {missing && (
        <span className="launcher-repo-error" role="alert">
          {type.label} needs a model: a free OpenRouter id such as
          openrouter/free, or a local provider's model.
        </span>
      )}
    </span>
  );
}

// ⌘K-style launcher: pick which agent/CLI to open in a new pane. (Atelier's
// command-palette feel; keyboard-first with Escape to dismiss.)
// A digit typed into a field is text, not a shortcut: a model id such as
// opus-4-1 holds digits, and pressing one must not launch a session.
function isTypingTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  const tag = el?.tagName?.toLowerCase();
  return (
    tag === "input" ||
    tag === "textarea" ||
    tag === "select" ||
    el?.isContentEditable === true
  );
}

export function SessionLauncher({
  onPick,
  onClose,
  project,
  modelCatalog,
}: {
  onPick: (t: SessionType, isolate: boolean, model?: string) => void;
  onClose: () => void;
  project: string | null;
  modelCatalog: ReturnType<typeof useModelCatalog>;
}) {
  // Isolation is the default — new sessions get their own worktree unless you
  // turn it off, and that choice is remembered.
  const [isolate, setIsolate] = useState(() => {
    try {
      return readStored("isolate") !== "0";
    } catch {
      return true;
    }
  });
  const [isRepo, setIsRepo] = useState<boolean | null>(null);
  const [initError, setInitError] = useState<string | null>(null);
  const [initializing, setInitializing] = useState(false);

  // Initialize models state from localStorage once
  const [models, setModels] = useState<Map<string, string>>(() => {
    const initial = new Map<string, string>();
    for (const t of SESSION_TYPES) {
      if (t.modelFlag) {
        const stored = readStored(`model:${t.id}`);
        initial.set(t.id, stored || "");
      }
    }
    return initial;
  });

  // Which CLI was picked without the model it requires, so the row can say so
  // instead of spawning a pane that fails on the backend's guard.
  const [modelMissing, setModelMissing] = useState<string | null>(null);

  const effectiveIsolate = isolate && isRepo !== false;

  function pick(t: SessionType) {
    const model = models.get(t.id)?.trim() || undefined;
    if (t.modelRequired && !model) {
      setModelMissing(t.id);
      return;
    }
    setModelMissing(null);
    onPick(t, effectiveIsolate, model);
  }

  async function runGitInit() {
    if (!project || initializing) return;
    setInitializing(true);
    setInitError(null);
    try {
      await initProjectRepo(project);
      setIsRepo(await projectIsRepo(project));
    } catch (e) {
      setInitError(typeof e === "string" ? e : "git init failed");
    } finally {
      setInitializing(false);
    }
  }

  useEffect(() => {
    try {
      writeStored("isolate", isolate ? "1" : "0");
    } catch {
      /* ignore */
    }
  }, [isolate]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
      if (isTypingTarget(e.target)) return;
      const n = Number(e.key);
      if (n >= 1 && n <= SESSION_TYPES.length) {
        pick(SESSION_TYPES[n - 1]);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
    // pick closes over onPick, effectiveIsolate and models.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [onPick, onClose, effectiveIsolate, models]);

  // Sync model changes to localStorage when models change
  useEffect(() => {
    for (const [id, value] of models.entries()) {
      try {
        writeStored(`model:${id}`, value);
      } catch {
        /* ignore */
      }
    }
  }, [models]);

  return (
    <div className="launcher-backdrop" onClick={onClose}>
      <div className="launcher" onClick={(e) => e.stopPropagation()}>
        <div className="launcher-header">
          <div className="launcher-title">New session</div>
          <button
            type="button"
            className="ghost"
            onClick={modelCatalog.refresh}
            disabled={modelCatalog.loading}
          >
            Refresh models
          </button>
        </div>
        <div className="launcher-list">
          {SESSION_TYPES.map((t, i) => (
            <button
              key={t.id}
              className="launcher-item"
              onClick={() => pick(t)}
            >
              <span className="dot" style={{ background: t.color }} />
              <span className="ll-label">{t.label}</span>
              <span className="ll-cmd">
                {t.program} {t.args.join(" ")}
                {t.modelFlag && (
                  <ModelPicker
                    type={t}
                    catalog={modelCatalog.catalog[t.program]}
                    value={models.get(t.id) || ""}
                    onChange={(v) => {
                      const newModels = new Map(models);
                      newModels.set(t.id, v);
                      setModels(newModels);
                    }}
                    missing={modelMissing === t.id}
                  />
                )}
              </span>
              <kbd className="ll-key">{i + 1}</kbd>
            </button>
          ))}
        </div>
        <label className="launcher-opt" onClick={(e) => e.stopPropagation()}>
          <input
            type="checkbox"
            checked={effectiveIsolate}
            disabled={isRepo === false}
            onChange={(e) => setIsolate(e.target.checked)}
          />
          <span>
            <b>Isolate</b> — run in its own git worktree + branch, so this agent
            can't clash with the others' edits
          </span>
        </label>
        {isRepo === false && (
          <div className="launcher-repo-note" role="status">
            <span>Isolation needs a git repo — this folder isn't one.</span>
            <button type="button" onClick={runGitInit} disabled={initializing}>
              {initializing ? "Running git init…" : "Run git init"}
            </button>
            {initError && <span className="launcher-repo-error">{initError}</span>}
          </div>
        )}
        <div className="launcher-hint">
          Press 1–{SESSION_TYPES.length}, or Esc to cancel
        </div>
      </div>
    </div>
  );
}
