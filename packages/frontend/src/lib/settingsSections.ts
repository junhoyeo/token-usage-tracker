export const settingsSections = ["account", "visibility", "devices", "tokens", "data"] as const;
export type SettingsSection = (typeof settingsSections)[number];

export function settingsSection(value: string | null): SettingsSection {
  return settingsSections.find((section) => section === value) ?? "account";
}

/** Only the known panel identifier survives the sign-in round trip. */
export function settingsPath(section: SettingsSection): string {
  return section === "account" ? "/settings" : `/settings?section=${section}`;
}
