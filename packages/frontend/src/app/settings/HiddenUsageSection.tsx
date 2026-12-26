"use client";

import { useEffect, useMemo, useState } from "react";
import styled from "styled-components";
import { SOURCE_DISPLAY_NAMES } from "@/lib/constants";
import { mcpNameKey, type McpVisibility } from "@/lib/hiddenUsage/mcp";
import { formatCurrency, formatNumber } from "@/lib/utils";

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

type Kind = keyof HiddenLists;

const MODEL_FILTER_THRESHOLD = 12;

function clientLabel(key: string): string {
  return (SOURCE_DISPLAY_NAMES as Record<string, string>)[key] ?? key;
}

/** Entries from the stored usage, plus hidden keys no longer in it, so they can be unhidden. */
function withHiddenKeys(entries: UsageEntry[], hidden: string[]): UsageEntry[] {
  const present = new Set(entries.map((entry) => entry.key));
  const missing = hidden
    .filter((key) => !present.has(key))
    .map((key) => ({ key, tokens: 0, cost: 0 }));
  return [...entries, ...missing];
}

function sameSet(a: Set<string>, b: readonly string[]): boolean {
  return a.size === b.length && b.every((key) => a.has(key));
}

const Section = styled.section`
  border-radius: 16px;
  border: 1px solid;
  padding: 24px;
  margin-bottom: 24px;
`;

const SectionTitle = styled.h2`
  font-size: 18px;
  font-weight: 600;
  margin-bottom: 16px;
`;

const Description = styled.p`
  font-size: 14px;
  margin-bottom: 16px;
`;

const GroupTitle = styled.h3`
  font-size: 13px;
  font-weight: 600;
  margin: 20px 0 8px;
`;

const EntryList = styled.ul`
  max-height: 22rem;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 8px;
  list-style: none;
  padding: 0;
  margin: 0;
`;

const EntryRow = styled.li`
  flex-shrink: 0;
  border-radius: 12px;
  background: var(--service-surface-muted);
`;

const EntryLabel = styled.label`
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 16px;
  cursor: pointer;

  &:has(input:disabled) {
    cursor: not-allowed;
  }
`;

const EntryText = styled.span`
  display: flex;
  flex-direction: column;
  min-width: 0;
`;

const EntryName = styled.span`
  font-size: 14px;
  font-weight: 600;
  overflow-wrap: anywhere;
`;

const EntryMeta = styled.span`
  font-size: 13px;
  color: var(--service-text-muted);
`;

const HideToggle = styled.span`
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
  font-size: 13px;
`;

const FilterInput = styled.input`
  width: 100%;
  height: 36px;
  padding: 0 12px;
  margin-bottom: 8px;
  border-radius: 6px;
  border: 1px solid var(--service-border-strong);
  background: var(--service-canvas);
  color: var(--service-text);
  font-size: 14px;
`;

const Actions = styled.div`
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px;
  margin-top: 16px;
`;

const PrimaryButton = styled.button`
  height: 40px;
  padding: 0 14px;
  border-radius: 6px;
  border: 1px solid var(--v2-accent-strong);
  background: var(--v2-accent-strong);
  color: #ffffff;
  font-size: 14px;
  font-weight: 600;
  cursor: pointer;

  &:disabled {
    cursor: not-allowed;
    opacity: 0.6;
  }
`;

const SecondaryButton = styled.button`
  height: 38px;
  padding: 0 12px;
  border-radius: 6px;
  border: 1px solid var(--service-border-strong);
  background: var(--service-surface-muted);
  color: var(--service-text);
  font-size: 13px;
  font-weight: 600;
  cursor: pointer;

  &:disabled {
    cursor: not-allowed;
    opacity: 0.6;
  }
`;

const StatusText = styled.p<{ $error?: boolean }>`
  font-size: 13px;
  color: ${({ $error }) => ($error ? "#f85149" : "var(--service-text-muted)")};
`;

/**
 * Choose which clients, models and MCP server names to hide publicly.
 * The stored usage itself is never changed.
 */
export function HiddenUsageSection() {
  const [data, setData] = useState<HiddenUsageResponse | null>(null);
  const [draft, setDraft] = useState(() => draftFrom(null));
  const [modelFilter, setModelFilter] = useState("");
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [isSaving, setIsSaving] = useState(false);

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

  const clients = useMemo(
    () => (data ? withHiddenKeys(data.entries.clients, data.hidden.clients) : []),
    [data],
  );
  const models = useMemo(
    () => (data ? withHiddenKeys(data.entries.models, data.hidden.models) : []),
    [data],
  );
  const visibleModels = useMemo(() => {
    const query = modelFilter.trim().toLowerCase();
    if (!query) return models;
    return models.filter(
      (entry) => entry.key.toLowerCase().includes(query) || draft.models.has(entry.key),
    );
  }, [models, modelFilter, draft.models]);

  const mcpNames = useMemo(() => {
    if (!data) return [];
    const names = new Map<string, string | null>();
    for (const name of data.mcp.names) names.set(mcpNameKey(name), name);
    // Keep previously hidden names editable even if the latest submission omitted them.
    for (const key of data.mcp.hidden) {
      if (!names.has(key)) names.set(key, null);
    }
    return Array.from(names);
  }, [data]);

  const mcpDirty =
    data !== null &&
    (draft.hideAllMcp !== data.mcp.hideAll || !sameSet(draft.mcp, data.mcp.hidden));
  const isDirty =
    data !== null &&
    (mcpDirty ||
      !sameSet(draft.clients, data.hidden.clients) ||
      !sameSet(draft.models, data.hidden.models));

  function editDraft(next: typeof draft) {
    setMessage(null);
    setSaveError(null);
    setDraft(next);
  }

  function toggle(kind: Kind | "mcp", key: string) {
    const next = new Set(draft[kind]);
    if (next.has(key)) next.delete(key);
    else next.add(key);
    editDraft({ ...draft, [kind]: next });
  }

  async function save() {
    if (!data) return;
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

  function renderUsageEntry(kind: Kind, entry: UsageEntry) {
    const name = kind === "clients" ? clientLabel(entry.key) : entry.key;
    const clientNames = entry.clients?.map(clientLabel).join(", ");
    const totals = `${formatNumber(entry.tokens)} tokens · ${formatCurrency(entry.cost)}`;
    return renderEntry(kind, entry.key, name, clientNames ? `${totals} · ${clientNames}` : totals);
  }

  function renderEntry(kind: Kind | "mcp", key: string, name: string, detail?: string) {
    const hideAll = kind === "mcp" && draft.hideAllMcp;
    const hidden = hideAll || draft[kind].has(key);
    return (
      <EntryRow key={key}>
        <EntryLabel>
          <EntryText>
            <EntryName style={{ color: "var(--service-text)", opacity: hidden ? 0.6 : 1 }}>
              {name}
            </EntryName>
            {detail && <EntryMeta>{detail}</EntryMeta>}
          </EntryText>
          <HideToggle style={{ color: "var(--service-text-muted)" }}>
            <input
              type="checkbox"
              checked={hidden}
              disabled={isSaving || hideAll}
              onChange={() => toggle(kind, key)}
            />
            Hidden
          </HideToggle>
        </EntryLabel>
      </EntryRow>
    );
  }

  return (
    <Section style={{ backgroundColor: "var(--service-surface)", borderColor: "var(--service-border)" }}>
      <SectionTitle style={{ color: "var(--service-text)" }}>Public visibility</SectionTitle>
      <Description style={{ color: "var(--service-text-muted)" }}>
        Choose which names to hide on public pages. Your profile groups hidden clients and models
        under &quot;Hidden by owner.&quot; Your totals, ranks and submitted data stay the same.
      </Description>

      {loadError && <StatusText $error role="alert">{loadError}</StatusText>}
      {!data && !loadError && <StatusText>Loading visibility settings...</StatusText>}

      {data && clients.length === 0 && models.length === 0 && (
        <StatusText>No clients or models submitted yet.</StatusText>
      )}

      {data && clients.length > 0 && (
        <>
          <GroupTitle style={{ color: "var(--service-text)" }}>Clients</GroupTitle>
          <EntryList>{clients.map((entry) => renderUsageEntry("clients", entry))}</EntryList>
        </>
      )}

      {data && models.length > 0 && (
        <>
          <GroupTitle style={{ color: "var(--service-text)" }}>Models</GroupTitle>
          {models.length > MODEL_FILTER_THRESHOLD && (
            <FilterInput
              type="search"
              aria-label="Filter models"
              placeholder="Filter models"
              value={modelFilter}
              onChange={(event) => setModelFilter(event.target.value)}
            />
          )}
          <EntryList>{visibleModels.map((entry) => renderUsageEntry("models", entry))}</EntryList>
        </>
      )}

      {data && (
        <>
          <GroupTitle style={{ color: "var(--service-text)" }}>MCP server names</GroupTitle>
          <Description style={{ color: "var(--service-text-muted)" }}>
            MCP server names are public by default. Tokscale still collects hidden names for analytics.
          </Description>
          <EntryList aria-label="MCP server names">
            <EntryRow>
              <EntryLabel>
                <EntryText>
                  <EntryName>Hide all MCP server names</EntryName>
                  <EntryMeta>
                    Includes future submissions.
                    {draft.hideAllMcp && " Turn off to restore individual choices."}
                  </EntryMeta>
                </EntryText>
                <input
                  type="checkbox"
                  checked={draft.hideAllMcp}
                  disabled={isSaving}
                  onChange={(event) => editDraft({ ...draft, hideAllMcp: event.target.checked })}
                />
              </EntryLabel>
            </EntryRow>
            {mcpNames.map(([key, name]) =>
              renderEntry(
                "mcp",
                key,
                name ?? key,
                name === null ? "Not in your latest submission" : undefined,
              ),
            )}
          </EntryList>
          {data.mcp.hideAll && !draft.hideAllMcp && (
            <StatusText role="alert">
              Saving will make unchecked names and new MCP server names public.
            </StatusText>
          )}
        </>
      )}

      {data && (
        <Actions>
          <PrimaryButton type="button" disabled={!isDirty || isSaving} onClick={save}>
            {isSaving ? "Saving..." : "Save visibility"}
          </PrimaryButton>
          <SecondaryButton
            type="button"
            disabled={!isDirty || isSaving}
            onClick={() => editDraft(draftFrom(data))}
          >
            Undo changes
          </SecondaryButton>
          {saveError && <StatusText $error role="alert">{saveError}</StatusText>}
          {message && <StatusText role="status">{message}</StatusText>}
        </Actions>
      )}
    </Section>
  );
}
