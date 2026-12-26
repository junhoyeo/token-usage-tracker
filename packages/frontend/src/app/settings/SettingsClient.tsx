"use client";

import { useEffect, useState } from "react";
import { useRouter } from "nextjs-toploader/app";
import { settingsPath, settingsSection, type SettingsSection } from "@/lib/settingsSections";
import { Notice } from "@/components/boardui";
import { SettingsFrame } from "./SettingsFrame";
import board from "@/components/boardui/board.module.css";
import { PublicFooter } from "@/components/layout/PublicFooter";
import { Navigation } from "@/components/layout/Navigation";
import { AccountPanel, type SettingsUser } from "./AccountPanel";
import { DevicesPanel, TokensPanel, type ApiToken, type SettingsDevice } from "./AccessPanels";
import { DataPanel } from "./DataPanel";
import { HiddenUsageSection } from "./HiddenUsageSection";
import styles from "./Settings.module.css";

function currentSection() {
  return settingsSection(new URLSearchParams(window.location.search).get("section"));
}

async function fetchApiTokens(): Promise<ApiToken[]> {
  const tokensResponse = await fetch("/api/settings/tokens");
  const tokensData = await tokensResponse.json();
  if (!tokensResponse.ok || !Array.isArray(tokensData.tokens)) throw new Error("Could not load API tokens");
  return tokensData.tokens;
}

async function fetchDevices(username: string): Promise<SettingsDevice[]> {
  const devicesResponse = await fetch(
    `/api/users/${encodeURIComponent(username)}/devices`
  );
  const devicesData = await devicesResponse.json();
  if (!devicesResponse.ok || !Array.isArray(devicesData.devices)) throw new Error("Could not load devices");
  return devicesData.devices;
}

export default function SettingsClient() {
  const { push } = useRouter();
  const [active, setActive] = useState<SettingsSection>("account");
  const [user, setUser] = useState<SettingsUser | null>(null);
  const [tokens, setTokens] = useState<ApiToken[]>([]);
  const [devices, setDevices] = useState<SettingsDevice[]>([]);
  const [dataVersion, setDataVersion] = useState(0);
  const [failed, setFailed] = useState({ tokens: false, devices: false });

  function chooseSection(next: SettingsSection) {
    if (next === active) return;
    window.history.pushState(null, "", settingsPath(next));
    setActive(next);
  }

  useEffect(() => {
    let cancelled = false;
    const restoreSection = () => setActive(currentSection());
    window.addEventListener("popstate", restoreSection);

    async function loadSettings() {
      try {
        const sessionResponse = await fetch("/api/auth/session");
        const { user: owner } = await sessionResponse.json();
        if (cancelled) return;
        if (!owner) {
          const target = settingsPath(currentSection());
          push(`/api/auth/github?returnTo=${encodeURIComponent(target)}`);
          return;
        }
        const [loadedTokens, loadedDevices] = await Promise.all([
          fetchApiTokens().catch(() => null),
          fetchDevices(owner.username).catch(() => null),
        ]);
        if (cancelled) return;
        restoreSection();
        setUser(owner);
        setTokens(loadedTokens ?? []);
        setDevices(loadedDevices ?? []);
        setFailed({ tokens: !loadedTokens, devices: !loadedDevices });
      } catch {
        if (!cancelled) push("/leaderboard");
      }
    }

    void loadSettings();
    return () => {
      cancelled = true;
      window.removeEventListener("popstate", restoreSection);
    };
  }, [push]);

  return (
    <div className="service-page-shell">
      <Navigation />
      <main id="main-content" className={`${board.theme} ${styles.main}`}>
        {!user ? (
          <div className={styles.loading} role="status">Loading settings...</div>
        ) : (
          <SettingsFrame
            username={user.username}
            active={active}
            onSelect={chooseSection}
            counts={{
              devices: failed.devices ? undefined : devices.length,
              tokens: failed.tokens ? undefined : tokens.length,
            }}
          >
            <div className={styles.panel} hidden={active !== "account"}>
              <AccountPanel user={user} onUserChange={setUser} onManage={() => chooseSection("visibility")} />
            </div>
            <div className={styles.panel} hidden={active !== "visibility"}>
              <HiddenUsageSection key={dataVersion} />
            </div>
            <div className={styles.panel} hidden={active !== "devices"}>
              {failed.devices
                ? <Notice tone="error">Could not load devices. Refresh the page to try again.</Notice>
                : <DevicesPanel devices={devices} setDevices={setDevices} />}
            </div>
            <div className={styles.panel} hidden={active !== "tokens"}>
              {failed.tokens
                ? <Notice tone="error">Could not load API tokens. Refresh the page to try again.</Notice>
                : <TokensPanel tokens={tokens} setTokens={setTokens} active={active === "tokens"} />}
            </div>
            {active === "data" && (
              <DataPanel
                onDataDeleted={() => {
                  setDevices([]);
                  setFailed((previous) => ({ ...previous, devices: false }));
                  setDataVersion((version) => version + 1);
                }}
              />
            )}
          </SettingsFrame>
        )}
      </main>
      <PublicFooter />
    </div>
  );
}
