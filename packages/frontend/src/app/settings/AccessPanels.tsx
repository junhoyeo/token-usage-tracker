"use client";

import { Fragment, useState, type Dispatch, type FormEvent, type SetStateAction } from "react";
import { RiAddLine, RiComputerLine, RiFileCopyLine, RiKey2Line } from "@remixicon/react";
import { Button, Input, Notice, SettingsGroup, SettingsRow } from "@/components/boardui";
import { deviceDisplayLabel } from "@/lib/devices/shared";
import { formatRelativeTime } from "@/lib/format";
import { formatCurrency, formatNumber } from "@/lib/utils";
import styles from "./AccessPanels.module.css";

export interface ApiToken {
  id: string;
  name: string;
  createdAt: string;
  lastUsedAt: string | null;
}

// Subset of GET /api/users/[username]/devices we render here. That public
// endpoint already aggregates usage per device, so settings reuses it with
// the session user's username instead of adding a private listing route.
export interface SettingsDevice {
  id: string;
  deviceKey: string;
  /** Resolved label (custom name or fallback) — what we render. */
  displayName: string;
  /** Raw user-set name (null = never renamed) — what we edit. */
  customName: string | null;
  lastSubmittedAt: string | null;
  totalTokens: number;
  totalCost: number;
  activeDays: number;
}

// Mirror the server-side RenameBodySchema in
// /api/settings/devices/[deviceId]/route.ts (varchar(120), no control chars).
const DEVICE_NAME_MAX_LENGTH = 120;
const DEVICE_NAME_CONTROL_CHARS = /\p{C}/u;

function validateDeviceName(name: string): string | null {
  if (name.length > DEVICE_NAME_MAX_LENGTH) {
    return `Device name must be ${DEVICE_NAME_MAX_LENGTH} characters or fewer`;
  }
  if (DEVICE_NAME_CONTROL_CHARS.test(name)) {
    return "Device name must not contain control characters";
  }
  return null;
}

export function TokensPanel({ tokens, setTokens, active = true }: {
  active?: boolean;
  tokens: ApiToken[];
  setTokens: Dispatch<SetStateAction<ApiToken[]>>;
}) {
  const [tokenName, setTokenName] = useState("CI token");
  const [revealed, setRevealed] = useState<{ id: string; value: string } | null>(null);
  const [pending, setPending] = useState<"create" | "copy" | "revoke" | null>(null);
  const [notice, setNotice] = useState<{ tone: "error" | "success"; text: string } | null>(null);
  const [revokeErrorId, setRevokeErrorId] = useState<string | null>(null);

  async function createToken(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) return;
    setPending("create");
    setNotice(null);
    try {
      const response = await fetch("/api/settings/tokens", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: tokenName }),
      });
      const { token }: { token?: ApiToken & { token: string } } = await response.json();
      if (!response.ok || !token?.token) {
        setNotice({ tone: "error", text: "Failed to create token." });
        return;
      }

      // Only metadata belongs in the list, even while the new secret is visible.
      const { id, name, createdAt, lastUsedAt } = token;
      setTokens((current) => [
        { id, name, createdAt, lastUsedAt },
        ...current.filter((item) => item.id !== id),
      ]);
      setRevealed({ id, value: token.token });
    } catch {
      setNotice({ tone: "error", text: "Failed to create token." });
    } finally {
      setPending(null);
    }
  }

  function finishCopy() {
    setRevealed(null);
    setNotice({ tone: "success", text: "Token copied." });
  }

  async function copyToken() {
    if (!revealed || pending) return;
    setPending("copy");
    try {
      await navigator.clipboard.writeText(revealed.value);
      finishCopy();
    } catch {
      setNotice({ tone: "error", text: "Could not copy the token. Select it and copy it manually." });
    } finally {
      setPending(null);
    }
  }

  async function revokeToken(token: ApiToken) {
    if (!window.confirm(`Revoke "${token.name}"? Any apps using this token will lose access.`)) return;
    setPending("revoke");
    setRevokeErrorId(null);
    try {
      const response = await fetch(`/api/settings/tokens/${token.id}`, { method: "DELETE" });
      if (!response.ok) {
        setRevokeErrorId(token.id);
        return;
      }
      setTokens((current) => current.filter((item) => item.id !== token.id));
      if (revealed?.id === token.id) {
        setRevealed(null);
        setNotice(null);
      }
    } catch {
      setRevokeErrorId(token.id);
    } finally {
      setPending(null);
    }
  }

  // Let a pending create finish across tab changes, without leaving the
  // one-time secret in the DOM while another section is selected.
  if (!active) return null;

  return (
    <>
      <SettingsGroup
        title="New API token"
        description={<>Create a token for CI, or run <code className={styles.command}>tokscale login</code> in your terminal.</>}
      >
        {revealed ? (
          <SettingsRow>
            <label htmlFor="created-token">Copy this token now. It will not be shown again.</label>
            <div className={`${styles.controls} ${styles.reveal}`}>
              <Input
                id="created-token"
                className={styles.secret}
                value={revealed.value}
                readOnly
                autoFocus
                autoComplete="off"
                spellCheck={false}
                onFocus={(event) => event.currentTarget.select()}
                onCopy={(event) => {
                  const input = event.currentTarget;
                  if (input.selectionStart !== 0 || input.selectionEnd !== input.value.length) return;
                  // Write the selection before removing the field on a manual copy.
                  event.clipboardData.setData("text/plain", input.value);
                  event.preventDefault();
                  finishCopy();
                }}
              />
              <div className={styles.actions}>
                <Button leadingIcon={RiFileCopyLine} onClick={copyToken} disabled={!!pending}>
                  {pending === "copy" ? "Copying..." : "Copy"}
                </Button>
                <Button variant="secondary" disabled={!!pending} onClick={() => {
                  setRevealed(null);
                  setNotice(null);
                }}>
                  Hide
                </Button>
              </div>
            </div>
          </SettingsRow>
        ) : (
          <SettingsRow label={<label htmlFor="token-name">Token name</label>} stack>
            <form className={styles.controls} onSubmit={createToken}>
              <Input
                id="token-name"
                maxLength={100}
                value={tokenName}
                disabled={!!pending}
                onChange={(event) => {
                  setTokenName(event.target.value);
                  setNotice(null);
                }}
              />
              <Button type="submit" leadingIcon={RiAddLine} disabled={!!pending}>
                {pending === "create" ? "Creating..." : "Create token"}
              </Button>
            </form>
          </SettingsRow>
        )}
        {notice && <Notice tone={notice.tone}>{notice.text}</Notice>}
      </SettingsGroup>

      <SettingsGroup title="Active tokens">
        {tokens.length === 0 && <SettingsRow icon={RiKey2Line} label="No API tokens yet." />}
        {tokens.map((token) => (
          <Fragment key={token.id}>
            <SettingsRow
              icon={RiKey2Line}
              label={<bdi id={`token-${token.id}`}>{token.name}</bdi>}
              description={
                <div className={styles.details}>
                  <span>Created {new Date(token.createdAt).toLocaleDateString()}</span>
                  <span>{token.lastUsedAt ? `Last used ${new Date(token.lastUsedAt).toLocaleDateString()}` : "Never used"}</span>
                </div>
              }
            >
              <Button
                variant="dangerQuiet"
                size="small"
                aria-describedby={`token-${token.id}`}
                disabled={!!pending}
                onClick={() => revokeToken(token)}
              >
                Revoke
              </Button>
            </SettingsRow>
            {revokeErrorId === token.id && <Notice tone="error">Failed to revoke token.</Notice>}
          </Fragment>
        ))}
      </SettingsGroup>
    </>
  );
}

export function DevicesPanel({ devices, setDevices }: {
  devices: SettingsDevice[];
  setDevices: Dispatch<SetStateAction<SettingsDevice[]>>;
}) {
  // Keep the last selection to return focus to Rename when its editor closes.
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [draft, setDraft] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  function closeEditor() {
    setDraft(null);
    setError(null);
  }

  async function saveDevice(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (saving || draft === null || !selectedId) return;
    const name = draft.trim();
    const invalid = validateDeviceName(name);
    if (invalid) {
      setError(invalid);
      return;
    }

    setSaving(true);
    setError(null);
    try {
      const response = await fetch(`/api/settings/devices/${selectedId}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: name || null }),
      });
      const data = await response.json();
      if (!response.ok || !data.device) {
        setError(data.error || "Failed to rename device.");
        return;
      }
      const { deviceKey, displayName } = data.device;
      setDevices((current) => current.map((device) =>
        device.id === selectedId
          ? {
              ...device,
              displayName: deviceDisplayLabel(deviceKey, displayName),
              customName: displayName ?? null,
            }
          : device
      ));
      closeEditor();
    } catch {
      setError("Failed to rename device.");
    } finally {
      setSaving(false);
    }
  }

  return (
    <SettingsGroup title="Submission devices" description="Device names appear on your public profile.">
      {devices.length === 0 && (
        <SettingsRow
          icon={RiComputerLine}
          label="No devices yet."
          description={<>Run <code className={styles.command}>bunx tokscale submit</code> to register this machine.</>}
        />
      )}
      {devices.map((device) => selectedId === device.id && draft !== null ? (
        <Fragment key={device.id}>
          <SettingsRow
            label={<label htmlFor="device-name">Device name</label>}
            description="Leave blank to reset."
            icon={RiComputerLine}
            stack
          >
            <form
              className={styles.controls}
              onSubmit={saveDevice}
              onKeyDown={(event) => {
                if (event.key === "Escape" && !event.nativeEvent.isComposing && !saving) {
                  event.preventDefault();
                  closeEditor();
                }
              }}
            >
              <Input
                id="device-name"
                value={draft}
                placeholder={deviceDisplayLabel(device.deviceKey, null)}
                maxLength={DEVICE_NAME_MAX_LENGTH}
                autoFocus
                disabled={saving}
                aria-invalid={!!error}
                onChange={(event) => {
                  setDraft(event.target.value);
                  setError(null);
                }}
              />
              <div className={styles.actions}>
                <Button type="submit" disabled={saving}>{saving ? "Saving..." : "Save"}</Button>
                <Button variant="secondary" disabled={saving} onClick={closeEditor}>Cancel</Button>
              </div>
            </form>
          </SettingsRow>
          {error && <Notice tone="error">{error}</Notice>}
        </Fragment>
      ) : (
        <SettingsRow
          key={device.id}
          icon={RiComputerLine}
          label={<bdi id={`device-${device.id}`}>{device.displayName}</bdi>}
          description={
            <div className={styles.details}>
              <span>{formatNumber(device.totalTokens)} tokens</span>
              <span>{formatCurrency(device.totalCost)}</span>
              <span>{device.activeDays} active {device.activeDays === 1 ? "day" : "days"}</span>
              <span>Last submit {formatRelativeTime(device.lastSubmittedAt)}</span>
            </div>
          }
        >
          <Button
            size="small"
            variant="secondary"
            aria-describedby={`device-${device.id}`}
            disabled={saving}
            autoFocus={selectedId === device.id}
            onClick={() => {
              setSelectedId(device.id);
              setDraft(device.customName ?? "");
              setError(null);
            }}
          >
            Rename
          </Button>
        </SettingsRow>
      ))}
    </SettingsGroup>
  );
}
