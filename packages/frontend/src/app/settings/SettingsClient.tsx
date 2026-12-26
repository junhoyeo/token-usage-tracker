"use client";

import { useEffect, useState } from "react";
import Link from "next/link";
import { useRouter } from "nextjs-toploader/app";
import {
  RiArrowRightUpLine,
  RiComputerLine,
  RiDatabase2Line,
  RiEyeLine,
  RiKey2Line,
  RiUser3Line,
} from "@remixicon/react";
import { settingsPath, settingsSection, settingsSections, type SettingsSection } from "@/lib/settingsSections";
import { Notice, Tab, TabList, TabPanel, Tabs } from "@/components/boardui";
import board from "@/components/boardui/board.module.css";
import { PublicFooter } from "@/components/layout/PublicFooter";
import { Navigation } from "@/components/layout/Navigation";
import { AccountPanel, type SettingsUser } from "./AccountPanel";
import { DevicesPanel, TokensPanel, type ApiToken, type SettingsDevice } from "./AccessPanels";
import { DataPanel } from "./DataPanel";
import { HiddenUsageSection } from "./HiddenUsageSection";
import styles from "./Settings.module.css";

const sections = {
  account: { label: "Account", icon: RiUser3Line },
  visibility: { label: "Visibility", icon: RiEyeLine },
  devices: { label: "Devices", icon: RiComputerLine },
  tokens: { label: "API tokens", icon: RiKey2Line },
  data: { label: "Data", icon: RiDatabase2Line },
};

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
    const restoreTab = () => setActive(currentSection());
    window.addEventListener("popstate", restoreTab);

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
        restoreTab();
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
      window.removeEventListener("popstate", restoreTab);
    };
  }, [push]);

  return (
    <div className="service-page-shell">
      <Navigation />
      <main id="main-content" className={`${board.theme} ${styles.main}`}>
        <header className={styles.titleRow}>
          <h1>Settings</h1>
          {user && (
            <Link className={styles.profileLink} href={`/u/${encodeURIComponent(user.username)}`} prefetch={false}>
              View profile <RiArrowRightUpLine size={17} aria-hidden />
            </Link>
          )}
        </header>
        {!user ? (
          <div className={styles.loading} role="status">Loading settings...</div>
        ) : (
          <Tabs selectedKey={active} onSelectionChange={(key) => chooseSection(settingsSection(String(key)))}>
            <TabList label="Settings">
              {settingsSections.map((id) => {
                const count = id === "devices" && !failed.devices ? devices.length
                  : id === "tokens" && !failed.tokens ? tokens.length : undefined;
                return (
                  <Tab key={id} id={id} icon={sections[id].icon} count={count}>
                    {sections[id].label}
                  </Tab>
                );
              })}
            </TabList>
            <TabPanel id="account" shouldForceMount>
              <AccountPanel user={user} onUserChange={setUser} onManage={() => chooseSection("visibility")} />
            </TabPanel>
            <TabPanel id="visibility" shouldForceMount>
              <HiddenUsageSection key={dataVersion} />
            </TabPanel>
            <TabPanel id="devices" shouldForceMount>
              {failed.devices
                ? <Notice tone="error">Could not load devices. Refresh the page to try again.</Notice>
                : <DevicesPanel devices={devices} setDevices={setDevices} />}
            </TabPanel>
            <TabPanel id="tokens" shouldForceMount>
              {failed.tokens
                ? <Notice tone="error">Could not load API tokens. Refresh the page to try again.</Notice>
                : <TokensPanel tokens={tokens} setTokens={setTokens} active={active === "tokens"} />}
            </TabPanel>
            <TabPanel id="data">
              <DataPanel
                onDataDeleted={() => {
                  setDevices([]);
                  setFailed((previous) => ({ ...previous, devices: false }));
                  setDataVersion((version) => version + 1);
                }}
              />
            </TabPanel>
          </Tabs>
        )}
      </main>
      <PublicFooter />
    </div>
  );
}
