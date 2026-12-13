"use client";

import { useEffect, useMemo, useState } from "react";
import styled from "styled-components";
import { SOURCE_DISPLAY_NAMES } from "@/lib/constants";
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
  hidden: HiddenLists;
  entries: { clients: UsageEntry[]; models: UsageEntry[] };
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
  display: flex;
  flex-direction: column;
  gap: 8px;
  list-style: none;
  padding: 0;
  margin: 0;
`;

const EntryRow = styled.li`
  border-radius: 12px;
`;

const EntryLabel = styled.label`
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 16px;
  cursor: pointer;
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
 * Settings section for `users.hidden_usage`: pick clients and models to hide
 * from every public surface. Loads and saves through
 * `/api/settings/hidden-usage`; the stored usage itself is never changed.
 */
export function HiddenUsageSection() {
  const [data, setData] = useState<HiddenUsageResponse | null>(null);
  const [draft, setDraft] = useState<{ clients: Set<string>; models: Set<string> }>({
    clients: new Set(),
    models: new Set(),
  });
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
        setData(loaded);
        setDraft({
          clients: new Set(loaded.hidden.clients),
          models: new Set(loaded.hidden.models),
        });
      })
      .catch(() => {
        if (!cancelled) setLoadError("Could not load your submitted clients and models.");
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

  const isDirty =
    data !== null &&
    (!sameSet(draft.clients, data.hidden.clients) || !sameSet(draft.models, data.hidden.models));

  function toggle(kind: Kind, key: string) {
    setMessage(null);
    setSaveError(null);
    setDraft((current) => {
      const next = new Set(current[kind]);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return { ...current, [kind]: next };
    });
  }

  function reset() {
    if (!data) return;
    setSaveError(null);
    setMessage(null);
    setDraft({
      clients: new Set(data.hidden.clients),
      models: new Set(data.hidden.models),
    });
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
          clients: Array.from(draft.clients),
          models: Array.from(draft.models),
        }),
      });
      const body = await response.json().catch(() => ({}));
      if (!response.ok) {
        const details = Array.isArray(body?.details) ? body.details.join("; ") : "";
        setSaveError([body?.error ?? "Failed to save", details].filter(Boolean).join(": "));
        return;
      }
      const hidden = body.hidden as HiddenLists;
      setData({ ...data, hidden });
      setDraft({ clients: new Set(hidden.clients), models: new Set(hidden.models) });
      setMessage("Saved. Public pages may take up to a minute to update.");
    } catch {
      setSaveError("Failed to save");
    } finally {
      setIsSaving(false);
    }
  }

  function renderEntry(kind: Kind, entry: UsageEntry) {
    const hidden = draft[kind].has(entry.key);
    const name = kind === "clients" ? clientLabel(entry.key) : entry.key;
    const clientNames = entry.clients?.map(clientLabel).join(", ");
    return (
      <EntryRow key={entry.key} style={{ backgroundColor: "var(--service-surface-muted)" }}>
        <EntryLabel>
          <EntryText>
            <EntryName style={{ color: "var(--service-text)", opacity: hidden ? 0.6 : 1 }}>
              {name}
            </EntryName>
            <EntryMeta style={{ color: "var(--service-text-muted)" }}>
              {formatNumber(entry.tokens)} tokens · {formatCurrency(entry.cost)}
              {clientNames ? ` · ${clientNames}` : ""}
            </EntryMeta>
          </EntryText>
          <HideToggle style={{ color: "var(--service-text-muted)" }}>
            <input
              type="checkbox"
              checked={hidden}
              disabled={isSaving}
              onChange={() => toggle(kind, entry.key)}
            />
            Hidden
          </HideToggle>
        </EntryLabel>
      </EntryRow>
    );
  }

  return (
    <Section style={{ backgroundColor: "var(--service-surface)", borderColor: "var(--service-border)" }}>
      <SectionTitle style={{ color: "var(--service-text)" }}>Hidden clients and models</SectionTitle>
      <Description style={{ color: "var(--service-text-muted)" }}>
        Stop listing clients or models by name on your public profile, model pages and filtered
        leaderboard searches. Your totals and ranks still include them, shown on your profile as one
        unnamed &quot;Hidden by owner&quot; amount. Your submitted data is not changed.
      </Description>

      {loadError && <StatusText $error>{loadError}</StatusText>}
      {!data && !loadError && (
        <StatusText>Loading your submitted clients and models...</StatusText>
      )}

      {data && clients.length === 0 && models.length === 0 && (
        <StatusText>No submitted usage yet.</StatusText>
      )}

      {data && clients.length > 0 && (
        <>
          <GroupTitle style={{ color: "var(--service-text)" }}>Clients</GroupTitle>
          <EntryList>{clients.map((entry) => renderEntry("clients", entry))}</EntryList>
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
          <EntryList>{visibleModels.map((entry) => renderEntry("models", entry))}</EntryList>
        </>
      )}

      {data && (clients.length > 0 || models.length > 0) && (
        <Actions>
          <PrimaryButton type="button" disabled={!isDirty || isSaving} onClick={save}>
            {isSaving ? "Saving..." : "Save"}
          </PrimaryButton>
          <SecondaryButton type="button" disabled={!isDirty || isSaving} onClick={reset}>
            Reset
          </SecondaryButton>
          {saveError && <StatusText $error role="alert">{saveError}</StatusText>}
          {message && <StatusText role="status">{message}</StatusText>}
        </Actions>
      )}
    </Section>
  );
}
