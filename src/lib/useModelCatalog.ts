import { useCallback, useEffect, useRef, useState } from "react";
import { listClaudeModels, listModels } from "./ipc";

const CATALOG_PROGRAMS = ["codex", "opencode", "agy"];

export type ModelCatalogEntry = {
  models: string[];
  // Display names for ids whose own text says too little. Only claude fills
  // this in: its ids are aliases, and the name carries the version.
  labels?: Record<string, string>;
  loading: boolean;
  error?: string;
};

export function useModelCatalog() {
  const [catalog, setCatalog] = useState<Partial<Record<string, ModelCatalogEntry>>>({});
  const refreshing = useRef(false);

  const refresh = useCallback(() => {
    if (refreshing.current) return;
    refreshing.current = true;

    const fetches = CATALOG_PROGRAMS.map(async (program) => {
      setCatalog((current) => ({
        ...current,
        [program]: { models: current[program]?.models ?? [], loading: true },
      }));
      try {
        const models = await listModels(program);
        setCatalog((current) => ({ ...current, [program]: { models, loading: false } }));
      } catch (error) {
        const message = typeof error === "string"
          ? error
          : error instanceof Error ? error.message : "Failed to list models";
        setCatalog((current) => ({
          ...current,
          [program]: { models: current[program]?.models ?? [], loading: false, error: message },
        }));
      }
    });
    // claude's row works without this: a failure only costs the version in
    // each label, so it is dropped silently instead of shown as an error.
    const claude = (async () => {
      try {
        const found = await listClaudeModels();
        if (found.length === 0) return;
        setCatalog((current) => ({
          ...current,
          claude: {
            models: found.map((model) => model.alias),
            labels: Object.fromEntries(found.map((model) => [model.alias, model.name])),
            loading: false,
          },
        }));
      } catch {
        /* keep the built-in aliases */
      }
    })();
    void Promise.all([...fetches, claude]).then(() => { refreshing.current = false; });
  }, []);

  useEffect(refresh, [refresh]);

  return {
    catalog,
    refresh,
    loading: Object.values(catalog).some((entry) => entry?.loading),
  };
}
