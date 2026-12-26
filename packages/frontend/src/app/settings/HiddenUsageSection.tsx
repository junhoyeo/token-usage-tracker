"use client";

import { useEffect, useMemo, useRef, useState, type SyntheticEvent } from "react";
import { RiSearchLine, RiServerLine } from "@remixicon/react";
import { Button, Input, Notice, SettingsGroup, SettingsRow, Switch } from "@/components/boardui";
import { SOURCE_DISPLAY_NAMES } from "@/lib/constants";
import { mcpNameKey, type McpVisibility } from "@/lib/hiddenUsage/mcp";
import { formatCurrency, formatNumber } from "@/lib/utils";
import styles from "./Visibility.module.css";

interface UsageEntry {
  key: string;
  tokens: number;
  cost: number;
  clients?: string[];
}

interface HiddenLists {
  clients: string[];
  models: string[];
}

interface HiddenUsageResponse {
  revision: string;
  hidden: HiddenLists;
  entries: { clients: UsageEntry[]; models: UsageEntry[] };
  mcp: McpVisibility & { names: string[] };
}

function draftFrom(data: HiddenUsageResponse | null) {
  if (
    data &&
    (!data.revision ||
      !Array.isArray(data.mcp?.names) ||
      !Array.isArray(data.mcp.hidden) ||
      typeof data.mcp.hideAll !== "boolean")
  ) {
    throw new Error("Missing MCP visibility settings");
  }
  return {
    clients: new Set(data?.hidden.clients),
    models: new Set(data?.hidden.models),
    mcp: new Set(data?.mcp.hidden),
    hideAllMcp: data?.mcp.hideAll ?? false,
  };
}

type Kind = keyof HiddenLists | "mcp";

const FILTER_THRESHOLD = 6;
const lists = {
  mcp: { title: "MCP server names", filter: "Filter MCP server names", item: "MCP server" },
  clients: { title: "Clients", filter: "Filter clients", item: "client" },
  models: { title: "Models", filter: "Filter models", item: "model" },
};

function clientLabel(key: string): string {
  return (SOURCE_DISPLAY_NAMES as Record<string, string>)[key] ?? key;
}

function sameSet(a: Set<string>, b: readonly string[]): boolean {
  return a.size === b.length && b.every((key) => a.has(key));
}

interface Entry {
  key: string;
  name: string;
  detail?: string;
}

function visibilityEntries(data: HiddenUsageResponse, kind: Kind): Entry[] {
  const entries = new Map<string, Entry>();
  if (kind === "mcp") {
    for (const name of data.mcp.names) {
      const key = mcpNameKey(name);
      entries.set(key, { key, name });
    }
  } else {
    for (const { key, tokens, cost, clients } of data.entries[kind]) {
      const totals = `${formatNumber(tokens)} tokens · ${formatCurrency(cost)}`;
      const sources = clients?.map(clientLabel).join(", ");
      entries.set(key, {
        key,
        name: kind === "clients" ? clientLabel(key) : key,
        detail: sources ? `${totals} · ${sources}` : totals,
      });
    }
  }

  // Owners can still change a saved choice after its name disappears from their data.
  const hidden = kind === "mcp" ? data.mcp.hidden : data.hidden[kind];
  for (const key of hidden) {
    if (!entries.has(key)) {
      entries.set(key, {
        key,
        name: kind === "clients" ? clientLabel(key) : key,
        detail: kind === "mcp" ? "Not in your latest submission" : "No submitted usage",
      });
    }
  }
  return Array.from(entries.values());
}

function VisibilityList({ kind, entries, hidden, hideAll, isSaving, onChange }: {
  kind: Kind;
  entries: Entry[];
  hidden: Set<string>;
  hideAll: boolean;
  isSaving: boolean;
  onChange: (key: string, isPublic: boolean) => void;
}) {
  const [filter, setFilter] = useState("");
  const list = useRef<HTMLDivElement>(null);
  const searchable = entries.length > FILTER_THRESHOLD;
  const query = searchable ? filter.trim().toLowerCase() : "";
  const { title, filter: placeholder, item } = lists[kind];
  const matches = (entry: Entry) =>
    entry.name.toLowerCase().includes(query) || entry.key.toLowerCase().includes(query);
  const results = query ? entries.filter(matches) : entries;
  // Keep hidden models in reach without pushing a search match down a long list.
  const otherHidden = query && kind === "models"
    ? entries.filter((entry) => hidden.has(entry.key) && !matches(entry))
    : [];

  function renderEntry({ key, name, detail }: Entry) {
    const isPublic = !hideAll && !hidden.has(key);
    return (
      <SettingsRow key={key} className={styles.entry} label={name} description={detail}>
        <Switch
          className={styles.visibility}
          aria-label={`Show ${item} ${name} publicly`}
          isSelected={isPublic}
          isDisabled={isSaving || hideAll}
          onChange={(value) => onChange(key, value)}
        >
          <span aria-hidden="true">{isPublic ? "Public" : "Hidden"}</span>
        </Switch>
      </SettingsRow>
    );
  }

  return (
    <>
      {searchable && (
        <SettingsRow>
          <div className={styles.search}>
            <RiSearchLine size={17} aria-hidden />
            <Input
              type="search"
              aria-label={placeholder}
              placeholder={placeholder}
              value={filter}
              onChange={(event) => {
                setFilter(event.target.value);
                if (list.current) list.current.scrollTop = 0;
              }}
            />
            <span aria-live="polite" aria-atomic="true">
              {query ? `${results.length} of ${entries.length}` : `${entries.length} total`}
            </span>
          </div>
        </SettingsRow>
      )}
      <div ref={list} className={styles.list} role="group" aria-label={title}>
        {!results.length && <SettingsRow>No matches found.</SettingsRow>}
        {results.map(renderEntry)}
        {otherHidden.length > 0 && <p className={styles.otherHidden}>Other hidden models</p>}
        {otherHidden.map(renderEntry)}
      </div>
    </>
  );
}

/**
 * Choose which clients, models and MCP server names to hide publicly.
 * The stored usage itself is never changed.
 */
export function HiddenUsageSection() {
  const [data, setData] = useState<HiddenUsageResponse | null>(null);
  const [draft, setDraft] = useState(() => draftFrom(null));
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [isSaving, setIsSaving] = useState(false);
  const toolbar = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let cancelled = false;
    fetch("/api/settings/hidden-usage")
      .then(async (response) => {
        if (!response.ok) throw new Error("Failed to load");
        return (await response.json()) as HiddenUsageResponse;
      })
      .then((loaded) => {
        if (cancelled) return;
        setDraft(draftFrom(loaded));
        setData(loaded);
      })
      .catch(() => {
        if (!cancelled) setLoadError("Could not load your visibility settings. Refresh to try again.");
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const entries = useMemo(() => data && ({
    mcp: visibilityEntries(data, "mcp"),
    clients: visibilityEntries(data, "clients"),
    models: visibilityEntries(data, "models"),
  }), [data]);

  if (loadError) return <Notice tone="error">{loadError}</Notice>;
  if (!data || !entries) return <Notice>Loading visibility settings...</Notice>;

  const mcpDirty = draft.hideAllMcp !== data.mcp.hideAll || !sameSet(draft.mcp, data.mcp.hidden);
  const isDirty = mcpDirty ||
    !sameSet(draft.clients, data.hidden.clients) ||
    !sameSet(draft.models, data.hidden.models);

  function editDraft(next: typeof draft) {
    setMessage(null);
    setSaveError(null);
    setDraft(next);
  }

  function changeVisibility(kind: Kind, key: string, isPublic: boolean) {
    const next = new Set(draft[kind]);
    if (isPublic) next.delete(key);
    else next.add(key);
    editDraft({ ...draft, [kind]: next });
  }

  async function save() {
    if (!data || !isDirty || isSaving) return;
    setIsSaving(true);
    setSaveError(null);
    setMessage(null);
    try {
      const response = await fetch("/api/settings/hidden-usage", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          revision: data.revision,
          clients: Array.from(draft.clients),
          models: Array.from(draft.models),
          // Only replace the MCP policy when its controls changed.
          mcp: mcpDirty
            ? { hidden: Array.from(draft.mcp), hideAll: draft.hideAllMcp }
            : undefined,
        }),
      });
      const body = await response.json().catch(() => ({}));
      if (!response.ok || !body?.success) {
        const details = Array.isArray(body?.details) ? body.details.join("; ") : "";
        setSaveError([body?.error ?? "Failed to save", details].filter(Boolean).join(": "));
        return;
      }
      const saved: HiddenUsageResponse = {
        ...data,
        revision: body.revision,
        hidden: body.hidden,
        mcp: { ...body.mcp, names: data.mcp.names },
      };
      setDraft(draftFrom(saved));
      setData(saved);
      setMessage("Visibility settings saved.");
    } catch {
      setSaveError("Failed to save");
    } finally {
      setIsSaving(false);
    }
  }

  const renderList = (kind: Kind) => (
    <VisibilityList
      kind={kind}
      entries={entries[kind]}
      hidden={draft[kind]}
      hideAll={kind === "mcp" && draft.hideAllMcp}
      isSaving={isSaving}
      onChange={(key, isPublic) => changeVisibility(kind, key, isPublic)}
    />
  );

  const usageDescription =
    "Your profile groups hidden clients and models under “Hidden by owner.” Your totals, ranks and submitted data stay the same.";

  // Let native focus scrolling and the first dirty render finish before checking the sticky bar.
  function revealControl({ target }: SyntheticEvent) {
    if (!(target instanceof HTMLInputElement)) return;
    const control = target.closest("label") ?? target;
    requestAnimationFrame(() => {
      if (!toolbar.current || !control.isConnected) return;
      const overlap = control.getBoundingClientRect().bottom - toolbar.current.getBoundingClientRect().top;
      if (overlap > 0) window.scrollBy(0, overlap + 8);
    });
  }

  return (
    <div className={styles.section} onFocusCapture={revealControl} onChangeCapture={revealControl}>
      <SettingsGroup
        title={lists.mcp.title}
        description="MCP server names are public by default. Tokscale still collects hidden names for analytics."
      >
        <SettingsRow
          icon={RiServerLine}
          label="Show MCP server names publicly"
          description={draft.hideAllMcp
            ? "All current and future names are hidden. Turn on to restore your individual choices."
            : "Turn off to hide all names, including future submissions."}
        >
          <Switch
            aria-label="Show MCP server names publicly"
            isSelected={!draft.hideAllMcp}
            isDisabled={isSaving}
            onChange={(isPublic) => editDraft({ ...draft, hideAllMcp: !isPublic })}
          />
        </SettingsRow>
        {entries.mcp.length > 0 && renderList("mcp")}
      </SettingsGroup>

      {entries.clients.length > 0 && (
        <SettingsGroup title={lists.clients.title} description={usageDescription}>
          {renderList("clients")}
        </SettingsGroup>
      )}
      {entries.models.length > 0 && (
        <SettingsGroup
          title={lists.models.title}
          description={entries.clients.length
            ? "Turning off a model hides its name across all clients."
            : usageDescription}
        >
          {renderList("models")}
        </SettingsGroup>
      )}
      {!entries.clients.length && !entries.models.length && (
        <p className={styles.empty}>No clients or models submitted yet.</p>
      )}

      {isDirty && (
        <div ref={toolbar} className={styles.toolbar}>
          {data.mcp.hideAll && !draft.hideAllMcp && (
            <Notice tone="error">
              Saving makes all current and future names public except those you hide individually,
              even when a filter is active.
            </Notice>
          )}
          {saveError && <Notice tone="error">{saveError}</Notice>}
          <div className={styles.actions}>
            <span>Save applies to all visibility changes.</span>
            <div className={styles.buttons}>
              <Button
                variant="ghost"
                size="small"
                disabled={isSaving}
                onClick={() => editDraft(draftFrom(data))}
              >
                Undo changes
              </Button>
              <Button size="small" disabled={isSaving} onClick={save}>
                {isSaving ? "Saving..." : "Save visibility"}
              </Button>
            </div>
          </div>
        </div>
      )}
      {message && (
        <div ref={toolbar} className={styles.toolbar}>
          <Notice tone="success">{message}</Notice>
        </div>
      )}
    </div>
  );
}
