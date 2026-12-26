"use client";

import { useState } from "react";
import Image from "next/image";
import { useRouter } from "nextjs-toploader/app";
import {
  RiArrowRightSLine, RiCheckLine, RiEyeLine, RiFileCopyLine, RiGithubFill,
  RiGlobalLine, RiLinkM, RiMailLine, RiRefreshLine,
} from "@remixicon/react";
import { Button, Input, Notice, SettingsGroup, SettingsRow, SettingsValueField } from "@/components/boardui";
import { Select } from "@/components/ui/Select";
import { avatarSrc } from "@/lib/avatar";
import { DISPLAY_NAME_MAX_LENGTH, validateDisplayName } from "@/lib/validation/displayName";
import { COMMON_TIMEZONE_GROUPS, getBrowserTimeZone } from "@/lib/timezone";
import { useSettings } from "@/lib/useSettings";
import styles from "./Settings.module.css";

export interface SettingsUser {
  id: string;
  username: string;
  displayName: string | null;
  displayNameCustom?: boolean;
  avatarUrl: string | null;
  email: string | null;
}

function ProfileLink({ username }: { username: string }) {
  const [state, setState] = useState<"idle" | "copied" | "error">("idle");
  // AccountPanel is mounted only after the browser resolves the signed-in user.
  const path = `/u/${encodeURIComponent(username)}`;

  async function copy() {
    try {
      await navigator.clipboard.writeText(new URL(path, window.location.origin).href);
      setState("copied");
    } catch {
      setState("error");
    }
  }

  return (
    <SettingsRow label="Profile link" description="Based on your GitHub username." stack>
      <div className={styles.edit}>
        <SettingsValueField icon={RiLinkM}><bdi dir="ltr">{path}</bdi></SettingsValueField>
        <Button variant="secondary" leadingIcon={state === "copied" ? RiCheckLine : RiFileCopyLine} onClick={copy}>
          <span aria-live="polite">{state === "copied" ? "Copied" : "Copy URL"}</span>
        </Button>
      </div>
      {state === "error" && <Notice tone="error">Copy the address from the View profile link.</Notice>}
    </SettingsRow>
  );
}

export function AccountPanel({ user, onUserChange, onManage }: {
  user: SettingsUser;
  onManage: () => void;
  onUserChange: (user: SettingsUser) => void;
}) {
  const { push } = useRouter();
  const { timezone, setTimezone, mounted } = useSettings();
  const browserTimeZone = mounted ? getBrowserTimeZone() : "UTC";
  const [displayNameInput, setDisplayNameInput] = useState(user.displayName ?? "");
  const [isSyncingProfile, setIsSyncingProfile] = useState(false);
  const [profileSyncMessage, setProfileSyncMessage] = useState<string | null>(null);
  const [profileSyncError, setProfileSyncError] = useState<string | null>(null);
  const [isSavingDisplayName, setIsSavingDisplayName] = useState(false);
  const [displayNameMessage, setDisplayNameMessage] = useState<string | null>(null);
  const [displayNameError, setDisplayNameError] = useState<string | null>(null);

  const handleSyncGitHubProfile = async () => {
    setIsSyncingProfile(true);
    setProfileSyncMessage(null);
    setProfileSyncError(null);

    try {
      const response = await fetch("/api/settings/profile/sync", {
        method: "POST",
      });
      const data = await response.json();

      if (
        !response.ok &&
        typeof data.fallbackAuthUrl === "string" &&
        data.fallbackAuthUrl.startsWith("/") && !data.fallbackAuthUrl.startsWith("//")
      ) {
        push(data.fallbackAuthUrl);
        return;
      }

      if (!response.ok || !data.user) {
        throw new Error(data.error || "Failed to sync profile from GitHub");
      }

      const previousDisplayName = user.displayName ?? "";
      onUserChange(data.user);
      setDisplayNameInput((current) =>
        current === previousDisplayName
          ? (data.user.displayName ?? "")
          : current
      );
      setProfileSyncMessage(
        data.usernameChanged
          ? `Synced from GitHub — updated username to @${data.user.username}.`
          : "Profile is up to date with GitHub."
      );
    } catch (error) {
      setProfileSyncError(
        error instanceof Error
          ? error.message
          : "Failed to sync profile from GitHub"
      );
    } finally {
      setIsSyncingProfile(false);
    }
  };

  const submitDisplayNameUpdate = async (nextDisplayName: string | null) => {
    setIsSavingDisplayName(true);
    setDisplayNameMessage(null);
    setDisplayNameError(null);
    setProfileSyncMessage(null);

    try {
      const response = await fetch("/api/settings/profile", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ displayName: nextDisplayName }),
      });

      const data = await response.json();
      if (!response.ok || !data.user) {
        throw new Error(data.error || "Failed to update display name");
      }

      onUserChange(data.user);
      setDisplayNameInput(data.user.displayName ?? "");
      setDisplayNameMessage(
        data.user.displayNameCustom
          ? "Display name updated."
          : 'Custom display name cleared. Click "Sync from GitHub" to restore your GitHub name.'
      );
    } catch (error) {
      setDisplayNameError(
        error instanceof Error ? error.message : "Failed to update display name"
      );
    } finally {
      setIsSavingDisplayName(false);
    }
  };

  const handleSaveDisplayName = async (event: React.FormEvent) => {
    event.preventDefault();
    const trimmed = displayNameInput.trim();
    const validationError = validateDisplayName(trimmed);
    if (validationError) {
      setDisplayNameError(validationError);
      setDisplayNameMessage(null);
      return;
    }

    await submitDisplayNameUpdate(trimmed === "" ? null : trimmed);
  };

  const handleResetDisplayName = async () => {
    await submitDisplayNameUpdate(null);
  };

  const name = displayNameInput.trim();
  const hasDisplayNameChanges = name !== (user.displayName ?? "") || Boolean(name) !== Boolean(user.displayNameCustom);
  const busy = isSavingDisplayName || isSyncingProfile;

  return (
    <>
      <SettingsGroup title="Profile" description="Your name and photo appear on your public profile and the leaderboard.">
        <SettingsRow>
          <div className={styles.identity}>
            <div className={styles.person}>
              <span className={styles.photo}>
                <Image src={avatarSrc(user.avatarUrl, user.username, 52)} alt="" width={52} height={52} unoptimized />
                <span><RiGithubFill size={16} aria-hidden /></span>
              </span>
              <div className={styles.name}>
                <strong dir="auto">{user.displayName || user.username}</strong>
                <span>@{user.username}</span>
              </div>
            </div>
            <Button
              variant="secondary"
              leadingIcon={RiRefreshLine}
              aria-label={isSyncingProfile ? "Syncing..." : "Sync from GitHub"}
              aria-busy={isSyncingProfile}
              disabled={busy}
              onClick={handleSyncGitHubProfile}
            >
              {isSyncingProfile ? "Syncing..." : <>Sync<span className={styles.syncSource}> from GitHub</span></>}
            </Button>
          </div>
          {profileSyncError && <Notice tone="error">{profileSyncError}</Notice>}
          {profileSyncMessage && <Notice tone="success">{profileSyncMessage}</Notice>}
        </SettingsRow>
        <SettingsRow
          label={<label htmlFor="profile-display-name">Display name</label>}
          description={user.displayNameCustom ? "Reset to use your GitHub name." : "Save a custom name to keep it across syncs."}
          stack
        >
          <form onSubmit={handleSaveDisplayName} className={styles.edit}>
            <Input
              id="profile-display-name"
              value={displayNameInput}
              maxLength={DISPLAY_NAME_MAX_LENGTH}
              placeholder={user.username}
              disabled={busy}
              aria-invalid={!!displayNameError}
              onChange={(event) => {
                setDisplayNameInput(event.target.value);
                setDisplayNameMessage(null);
                setDisplayNameError(null);
              }}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  setDisplayNameInput(user.displayName ?? "");
                  setDisplayNameMessage(null);
                  setDisplayNameError(null);
                }
              }}
            />
            {user.displayNameCustom && (
              <Button variant="secondary" disabled={busy} onClick={handleResetDisplayName}>Reset</Button>
            )}
            <Button type="submit" disabled={busy || !hasDisplayNameChanges}>{isSavingDisplayName ? "Saving..." : "Save"}</Button>
          </form>
          {displayNameMessage && <Notice tone="success">{displayNameMessage}</Notice>}
          {displayNameError && <Notice tone="error">{displayNameError}</Notice>}
        </SettingsRow>
        <ProfileLink key={user.username} username={user.username} />
        {user.email && (
          <SettingsRow label="Email" description="Private. Synced from GitHub." stack>
            <SettingsValueField icon={RiMailLine}><bdi dir="ltr">{user.email}</bdi></SettingsValueField>
          </SettingsRow>
        )}
      </SettingsGroup>

      <SettingsGroup title="Preferences">
        <SettingsRow
          icon={RiGlobalLine}
          label={<label id="timezone-select-label" htmlFor="timezone-select">Display timezone</label>}
          description="Affects profile timestamps in this browser only. Usage days stay the same."
          stack
        >
          <Select
            id="timezone-select"
            className={styles.zone}
            aria-labelledby="timezone-select-label"
            value={timezone}
            options={[
              { value: "auto", label: `Auto (browser) — ${browserTimeZone}` },
              ...COMMON_TIMEZONE_GROUPS.map((group) => ({
                label: group.region,
                options: group.zones.map((zone) => ({
                  value: zone,
                  label: zone.replace(/_/g, " "),
                })),
              })),
              ...(timezone !== "auto" &&
              !COMMON_TIMEZONE_GROUPS.some((group) =>
                group.zones.includes(timezone),
              )
                ? [{ value: timezone, label: timezone.replace(/_/g, " ") }]
                : []),
            ]}
            onChange={setTimezone}
          />
        </SettingsRow>
        <SettingsRow
          icon={RiEyeLine}
          label="Public visibility"
          description="Choose which clients, models and MCP server names to show."
        >
          <button type="button" className={styles.manage} onClick={onManage} aria-label="Manage public visibility">
            Manage <RiArrowRightSLine size={16} aria-hidden />
          </button>
        </SettingsRow>
      </SettingsGroup>
    </>
  );
}
