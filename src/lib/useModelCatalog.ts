import { useCallback, useEffect, useRef, useState } from "react";
import { listModels } from "./ipc";

const CATALOG_PROGRAMS = ["codex", "opencode"];

export type ModelCatalogEntry = {
  models: string[];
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
    void Promise.all(fetches).then(() => { refreshing.current = false; });
  }, []);

  useEffect(refresh, [refresh]);

  return {
    catalog,
    refresh,
    loading: Object.values(catalog).some((entry) => entry?.loading),
  };
}
