"use client";

import { useState, useEffect, useCallback } from "react";
import { useRouter } from "nextjs-toploader/app";
import styled from "styled-components";
import { KeyIcon } from "@/components/ui/Icons";
import { Select } from "@/components/ui/Select";
import { Navigation } from "@/components/layout/Navigation";
import { Footer } from "@/components/layout/Footer";
import { deviceDisplayLabel } from "@/lib/devices/shared";
import {
  DISPLAY_NAME_MAX_LENGTH,
  validateDisplayName,
} from "@/lib/validation/displayName";
import { formatNumber, formatCurrency } from "@/lib/utils";
import { formatRelativeTime } from "@/lib/format";
import { useSettings } from "@/lib/useSettings";
import { COMMON_TIMEZONE_GROUPS, getBrowserTimeZone } from "@/lib/timezone";
import { avatarSrc } from "@/lib/avatar";
import { HiddenUsageSection } from "./HiddenUsageSection";

interface User {
  id: string;
  username: string;
  displayName: string | null;
  displayNameCustom?: boolean;
  avatarUrl: string | null;
  email: string | null;
}

interface ApiToken {
  id: string;
  name: string;
  createdAt: string;
  lastUsedAt: string | null;
}

interface CreatedApiToken extends ApiToken {
  token: string;
}

// Subset of GET /api/users/[username]/devices we render here. That public
// endpoint already aggregates usage per device, so settings reuses it with
// the session user's username instead of adding a private listing route.
interface SettingsDevice {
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

// ============================================================================
// Shared styled components
// ============================================================================

const PageWrapper = styled.div`
  min-height: 100vh;
  display: flex;
  flex-direction: column;
  background: var(--v2-glow) center top / 100% 720px no-repeat var(--service-canvas);
  color: var(--service-text);
`;

/* Clears the fixed navigation, like .service-main on the other pages. */
const MainContent = styled.main`
  flex: 1;
  max-width: 768px;
  margin: 0 auto;
  padding: 96px 24px 40px;
  width: 100%;

  @media (max-width: 520px) {
    padding: 88px 16px 40px;
  }
`;

const LoadingMain = styled.main`
  flex: 1;
  display: flex;
  align-items: center;
  justify-content: center;
`;

const Title = styled.h1`
  font-size: 30px;
  font-weight: bold;
  margin-bottom: 32px;
`;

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

const ProfileRow = styled.div`
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  flex-wrap: wrap;
`;

const ProfileWrapper = styled.div`
  display: flex;
  align-items: center;
  gap: 16px;
`;

const ProfileText = styled.p`
  font-weight: 500;
`;

const SmallText = styled.p`
  font-size: 14px;
`;

const CodeText = styled.code`
  padding: 2px 4px;
  border-radius: 4px;
  font-size: 12px;
`;

const Description = styled.p`
  font-size: 14px;
  margin-bottom: 16px;
`;

const FieldLabel = styled.label`
  display: block;
  font-size: 13px;
  font-weight: 600;
  margin-bottom: 8px;
`;

const ActionRow = styled.div`
  display: grid;
  grid-template-columns: 1fr auto;
  gap: 12px;
  margin-bottom: 16px;

  @media (max-width: 560px) {
    grid-template-columns: 1fr;
  }
`;

const TextInput = styled.input`
  height: 40px;
  padding: 0 12px;
  border-radius: 6px;
  border: 1px solid var(--service-border-strong);
  background: var(--service-canvas);
  color: var(--service-text);
  font-size: 14px;
`;

const TimezoneSelect = styled(Select)`
  --select-height: 40px;
  --select-max-width: 360px;
  --select-padding-x: 12px;
  --select-radius: 6px;
  --select-background: var(--service-canvas);
  --select-border-color: var(--service-border-strong);
  --select-font-size: 14px;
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
  transition: opacity 150ms;

  &:disabled {
    cursor: not-allowed;
    opacity: 0.6;
  }
`;

const TokenReveal = styled.div`
  padding: 12px;
  border-radius: 6px;
  border: 1px solid var(--color-success-fg);
  background: rgba(63, 185, 80, 0.08);
  margin-bottom: 16px;
`;

const TokenCodeRow = styled.div`
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  gap: 8px;
  margin-top: 8px;

  @media (max-width: 560px) {
    grid-template-columns: 1fr;
  }
`;

const TokenCode = styled.code`
  display: block;
  overflow-x: auto;
  white-space: nowrap;
  padding: 10px 12px;
  border-radius: 6px;
  background: var(--service-canvas);
  font-size: 13px;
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

const ErrorText = styled.p`
  color: #f85149;
  font-size: 13px;
  margin: -4px 0 16px;
`;

const EmptyState = styled.div`
  padding: 32px 0;
  text-align: center;
`;

const EmptyIcon = styled.div`
  margin: 0 auto 12px;
  opacity: 0.5;
`;

const EmptyText = styled.p`
  font-size: 14px;
  margin-top: 8px;
`;

const TokenList = styled.div`
  display: flex;
  flex-direction: column;
  gap: 12px;
`;

const TokenItem = styled.div`
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 16px;
  border-radius: 12px;
`;

const TokenInfo = styled.div`
  display: flex;
  align-items: center;
  gap: 12px;
`;

const IconWrapper = styled.div`
  color: var(--service-text-muted);
`;

const ProfileDisplayNameForm = styled.form`
  margin-top: 20px;
`;

const DeviceEditRow = styled.div<{ $columns?: 2 | 3 }>`
  display: grid;
  grid-template-columns: ${(props) =>
    props.$columns === 2
      ? "minmax(0, 1fr) auto"
      : "minmax(0, 1fr) auto auto"};
  gap: 8px;
  align-items: center;
  width: 100%;

  @media (max-width: 560px) {
    grid-template-columns: 1fr;
  }
`;


const DangerButton = styled.button`
  padding: 4px 12px;
  font-size: 12px;
  font-weight: 500;
  border-radius: 6px;
  border: 1px solid #F85149;
  background: transparent;
  color: #F85149;
  cursor: pointer;
  transition: all 150ms;
  &:hover { background: #F85149; color: #FFFFFF; }
`;

const InfoBanner = styled.div`
  padding: 12px 16px;
  border-radius: 6px;
  border: 1px solid var(--service-border);
  background: var(--service-surface-muted);
  color: var(--service-text-muted);
  font-size: 14px;
`;

const AvatarImg = styled.img`
  border-radius: 6px;
  object-fit: cover;
  flex-shrink: 0;
  box-shadow: 0 0 0 1px rgba(255, 255, 255, 0.1);
`;

const TokenName = styled.p`
  font-weight: 500;
`;

// ============================================================================
// Danger Zone styled components
// ============================================================================

const DangerSection = styled(Section)`
  border-color: rgba(248, 81, 73, 0.4);
`;

const DangerSectionTitle = styled(SectionTitle)`
  color: #F85149;
`;

const DangerActionRow = styled.div`
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 16px 0;

  &:not(:last-child) {
    border-bottom: 1px solid var(--service-border);
  }
`;

const DangerActionInfo = styled.div`
  flex: 1;
  min-width: 0;
`;

const DangerActionTitle = styled.p`
  font-size: 14px;
  font-weight: 500;
  color: var(--service-text);
  margin-bottom: 4px;
`;

const DangerActionDescription = styled.p`
  font-size: 13px;
  color: var(--service-text-muted);
`;

const DangerActionButton = styled(DangerButton)`
  flex-shrink: 0;
  padding: 6px 16px;
  font-size: 13px;
`;

// ============================================================================
// Confirmation modal styled components
// ============================================================================

const ModalOverlay = styled.div`
  position: fixed;
  inset: 0;
  z-index: 1000;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(0, 0, 0, 0.6);
  backdrop-filter: blur(4px);
`;

const ModalCard = styled.div`
  background: var(--service-surface);
  border: 1px solid var(--service-border-strong);
  border-radius: 16px;
  padding: 24px;
  max-width: 480px;
  width: calc(100% - 32px);
  box-shadow: 0 16px 48px rgba(0, 0, 0, 0.35);
`;

const ModalTitle = styled.h3`
  font-size: 16px;
  font-weight: 600;
  color: #F85149;
  margin-bottom: 12px;
`;

const ModalBody = styled.p`
  font-size: 14px;
  color: var(--service-text-muted);
  line-height: 1.5;
  margin-bottom: 20px;
`;

const ModalBulletList = styled.ul`
  list-style: disc;
  padding-left: 20px;
  margin-bottom: 20px;
  color: var(--service-text-muted);
  font-size: 14px;
  line-height: 1.6;
`;

const ModalInput = styled.input`
  width: 100%;
  padding: 8px 12px;
  border-radius: 6px;
  border: 1px solid var(--service-border);
  background: var(--service-surface-muted);
  color: var(--service-text);
  font-size: 14px;
  margin-bottom: 16px;
  outline: none;
  box-sizing: border-box;
  &:focus {
    border-color: #F85149;
    box-shadow: 0 0 0 2px rgba(248, 81, 73, 0.2);
  }
`;

const ModalActions = styled.div`
  display: flex;
  justify-content: flex-end;
  gap: 8px;
`;

const CancelButton = styled.button`
  padding: 6px 16px;
  font-size: 13px;
  font-weight: 500;
  border-radius: 6px;
  border: 1px solid var(--service-border);
  background: transparent;
  color: var(--service-text);
  cursor: pointer;
  transition: all 150ms;
  &:hover {
    background: var(--service-surface-muted);
  }
`;

const ConfirmDangerButton = styled.button<{ $disabled?: boolean }>`
  padding: 6px 16px;
  font-size: 13px;
  font-weight: 500;
  border-radius: 6px;
  border: 1px solid #F85149;
  background: ${({ $disabled }) => ($disabled ? "transparent" : "#F85149")};
  color: ${({ $disabled }) => ($disabled ? "rgba(248, 81, 73, 0.4)" : "#FFFFFF")};
  cursor: ${({ $disabled }) => ($disabled ? "not-allowed" : "pointer")};
  opacity: ${({ $disabled }) => ($disabled ? 0.5 : 1)};
  transition: all 150ms;
  &:hover {
    background: ${({ $disabled }) => ($disabled ? "transparent" : "#da3633")};
  }
`;

const StepIndicator = styled.div`
  display: flex;
  gap: 6px;
  margin-bottom: 16px;
`;

const StepDot = styled.div<{ $active: boolean }>`
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: ${({ $active }) => ($active ? "#F85149" : "var(--service-border)")};
  transition: background 150ms;
`;

// ============================================================================
// Confirmation modal component
// ============================================================================

type DangerAction = "delete-data" | "delete-account";

interface ConfirmationConfig {
  title: string;
  steps: Array<{
    body: React.ReactNode;
    confirmLabel: string;
  }>;
  typedConfirmation: string;
  onConfirm: () => Promise<void>;
}

const CONFIRMATION_CONFIGS: Record<DangerAction, ConfirmationConfig> = {
  "delete-data": {
    title: "Delete submitted data",
    steps: [
      {
        body: (
          <>
            <ModalBody>This will permanently remove all submitted usage data from your account:</ModalBody>
            <ModalBulletList>
              <li>Leaderboard entries</li>
              <li>Public profile stats</li>
              <li>Daily usage history</li>
            </ModalBulletList>
            <ModalBody style={{ marginBottom: 0 }}>
              Your account and API tokens will remain active. You can submit new data at any time.
            </ModalBody>
          </>
        ),
        confirmLabel: "I want to delete my data",
      },
      {
        body: (
          <ModalBody>
            This action <strong>cannot be undone</strong>. All your historical
            token usage and cost data will be permanently erased from the
            leaderboard and your public profile.
          </ModalBody>
        ),
        confirmLabel: "I understand, continue",
      },
    ],
    typedConfirmation: "delete my data",
    onConfirm: async () => {
      const res = await fetch("/api/settings/submitted-data", { method: "DELETE" });
      if (!res.ok) throw new Error("Failed to delete submitted data");
    },
  },
  "delete-account": {
    title: "Delete account",
    steps: [
      {
        body: (
          <>
            <ModalBody>This will permanently delete your entire account and all associated data:</ModalBody>
            <ModalBulletList>
              <li>User profile</li>
              <li>All submitted usage data</li>
              <li>Leaderboard entries</li>
              <li>API tokens and active sessions</li>
            </ModalBulletList>
            <ModalBody style={{ marginBottom: 0 }}>
              You will be signed out immediately. This cannot be reversed.
            </ModalBody>
          </>
        ),
        confirmLabel: "I want to delete my account",
      },
      {
        body: (
          <ModalBody>
            This action is <strong>permanent and irreversible</strong>. Your
            username will become available for others to register. All your data
            — submissions, tokens, sessions — will be wiped.
          </ModalBody>
        ),
        confirmLabel: "I understand, continue",
      },
    ],
    typedConfirmation: "delete my account",
    onConfirm: async () => {
      const res = await fetch("/api/settings/account", { method: "DELETE" });
      if (!res.ok) throw new Error("Failed to delete account");
    },
  },
};

function DangerConfirmationModal({
  action,
  onClose,
  onSuccess,
}: {
  action: DangerAction;
  onClose: () => void;
  onSuccess: () => void;
}) {
  const config = CONFIRMATION_CONFIGS[action];
  const totalSteps = config.steps.length + 1; // +1 for typed confirmation step
  const [step, setStep] = useState(0);
  const [typedValue, setTypedValue] = useState("");
  const [isSubmitting, setIsSubmitting] = useState(false);

  const isTypedStep = step === config.steps.length;
  const typedMatch = typedValue.toLowerCase().trim() === config.typedConfirmation;

  const handleConfirm = useCallback(async () => {
    if (isTypedStep) {
      if (!typedMatch || isSubmitting) return;
      setIsSubmitting(true);
      try {
        await config.onConfirm();
        onSuccess();
      } catch {
        alert(`Failed to ${action === "delete-data" ? "delete submitted data" : "delete account"}. Please try again.`);
        setIsSubmitting(false);
      }
    } else {
      setStep((s) => s + 1);
    }
  }, [isTypedStep, typedMatch, isSubmitting, config, onSuccess, action]);

  return (
    <ModalOverlay onClick={isSubmitting ? undefined : onClose}>
      <ModalCard onClick={(e) => e.stopPropagation()}>
        <StepIndicator>
          {["step-1", "step-2", "step-3"].slice(0, totalSteps).map((id, i) => (
            <StepDot key={id} $active={i <= step} />
          ))}
        </StepIndicator>

        <ModalTitle>⚠ {config.title}</ModalTitle>

        {isTypedStep ? (
          <>
            <ModalBody>
              Type <strong>{config.typedConfirmation}</strong> to confirm:
            </ModalBody>
            <ModalInput
              autoFocus
              value={typedValue}
              onChange={(e) => setTypedValue(e.target.value)}
              placeholder={config.typedConfirmation}
              onKeyDown={(e) => {
                if (e.key === "Enter" && typedMatch && !isSubmitting) {
                  handleConfirm();
                }
              }}
            />
          </>
        ) : (
          config.steps[step].body
        )}

        <ModalActions>
          <CancelButton onClick={onClose} disabled={isSubmitting}>
            Cancel
          </CancelButton>
          <ConfirmDangerButton
            $disabled={isTypedStep ? !typedMatch : false}
            disabled={(isTypedStep && !typedMatch) || isSubmitting}
            onClick={handleConfirm}
          >
            {isSubmitting
              ? "Deleting..."
              : isTypedStep
                ? config.steps[config.steps.length - 1].confirmLabel.replace("I understand, continue", "Delete permanently")
                : config.steps[step].confirmLabel}
          </ConfirmDangerButton>
        </ModalActions>
      </ModalCard>
    </ModalOverlay>
  );
}

function apiTokenListItem(token: CreatedApiToken): ApiToken {
  return {
    id: token.id,
    name: token.name,
    createdAt: token.createdAt,
    lastUsedAt: token.lastUsedAt,
  };
}

function prependApiToken(tokens: ApiToken[], token: ApiToken): ApiToken[] {
  return [token, ...tokens.filter((item) => item.id !== token.id)];
}

function mergeApiTokenList(
  serverTokens: ApiToken[],
  currentTokens: ApiToken[]
): ApiToken[] {
  const serverTokenIds = new Set(serverTokens.map((token) => token.id));
  const localTokens = currentTokens.filter(
    (token) => !serverTokenIds.has(token.id)
  );
  return [...localTokens, ...serverTokens];
}

async function fetchApiTokens(): Promise<ApiToken[]> {
  const tokensResponse = await fetch("/api/settings/tokens");
  const tokensData = await tokensResponse.json();
  return Array.isArray(tokensData.tokens) ? tokensData.tokens : [];
}

async function fetchDevices(username: string): Promise<SettingsDevice[]> {
  const devicesResponse = await fetch(
    `/api/users/${encodeURIComponent(username)}/devices`
  );
  if (!devicesResponse.ok) return [];
  const devicesData = await devicesResponse.json();
  return Array.isArray(devicesData.devices) ? devicesData.devices : [];
}

// ============================================================================
// Main component
// ============================================================================

export default function SettingsClient() {
  const router = useRouter();
  const { timezone, setTimezone, mounted } = useSettings();
  // Use the server-safe UTC label for the first render. The browser's zone can
  // differ from the server's, so reading it before hydration would make the
  // Auto option's text disagree with the SSR markup.
  const browserTimeZone = mounted ? getBrowserTimeZone() : "UTC";
  const [user, setUser] = useState<User | null>(null);
  const [tokens, setTokens] = useState<ApiToken[]>([]);
  const [isLoading, setIsLoading] = useState(true);
  const [dangerAction, setDangerAction] = useState<DangerAction | null>(null);
  const [tokenName, setTokenName] = useState("CI token");
  const [createdToken, setCreatedToken] = useState<CreatedApiToken | null>(null);
  const [isCreatingToken, setIsCreatingToken] = useState(false);
  const [createTokenError, setCreateTokenError] = useState<string | null>(null);
  const [devices, setDevices] = useState<SettingsDevice[]>([]);
  const [editingDeviceId, setEditingDeviceId] = useState<string | null>(null);
  const [editingDeviceName, setEditingDeviceName] = useState("");
  const [isSavingDeviceName, setIsSavingDeviceName] = useState(false);
  const [deviceError, setDeviceError] = useState<string | null>(null);
  const [isSyncingProfile, setIsSyncingProfile] = useState(false);
  const [profileSyncMessage, setProfileSyncMessage] = useState<string | null>(null);
  const [profileSyncError, setProfileSyncError] = useState<string | null>(null);
  const [displayNameInput, setDisplayNameInput] = useState("");
  const [isSavingDisplayName, setIsSavingDisplayName] = useState(false);
  const [displayNameMessage, setDisplayNameMessage] = useState<string | null>(null);
  const [displayNameError, setDisplayNameError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;

    async function loadSettings() {
      try {
        const sessionResponse = await fetch("/api/auth/session");
        const sessionData = await sessionResponse.json();
        if (cancelled) return;

        if (!sessionData.user) {
          router.push("/api/auth/github?returnTo=/settings");
          return;
        }

        const [loadedTokens, loadedDevices] = await Promise.all([
          fetchApiTokens().catch(() => []),
          fetchDevices(sessionData.user.username).catch(
            () => [] as SettingsDevice[]
          ),
        ]);

        if (!cancelled) {
          setUser(sessionData.user);
          setDisplayNameInput(sessionData.user.displayName ?? "");
          setTokens((current) => mergeApiTokenList(loadedTokens, current));
          setDevices(loadedDevices);
          setIsLoading(false);
        }
      } catch {
        if (!cancelled) {
          router.push("/leaderboard");
        }
      }
    }

    loadSettings();
    return () => {
      cancelled = true;
    };
  }, [router]);

  const handleRevokeToken = async (tokenId: string) => {
    if (!confirm("Are you sure you want to revoke this token?")) return;

    try {
      const response = await fetch(`/api/settings/tokens/${tokenId}`, {
        method: "DELETE",
      });

      if (response.ok) {
        setTokens(tokens.filter((t) => t.id !== tokenId));
      }
    } catch {
      alert("Failed to revoke token");
    }
  };

  const handleDangerSuccess = useCallback(() => {
    if (dangerAction === "delete-account") {
      // Account is gone — redirect to home.
      window.location.href = "/";
    } else {
      // Data deleted — close modal and stay.
      setDangerAction(null);
      alert("Submitted data has been deleted.");
    }
  }, [dangerAction]);

  const handleCreateToken = async () => {
    setIsCreatingToken(true);
    setCreateTokenError(null);

    try {
      const response = await fetch("/api/settings/tokens", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: tokenName }),
      });

      const data = await response.json();
      if (!response.ok || !data.token) {
        throw new Error(data.error || "Failed to create token");
      }

      setCreatedToken(data.token);
      setTokens((current) =>
        prependApiToken(current, apiTokenListItem(data.token))
      );
    } catch (error) {
      setCreateTokenError(error instanceof Error ? error.message : "Failed to create token");
    } finally {
      setIsCreatingToken(false);
    }
  };

  const startEditingDevice = (device: SettingsDevice) => {
    setEditingDeviceId(device.id);
    setDeviceError(null);
    // Pre-fill from the raw custom name, not the resolved display label, so
    // an unnamed device starts empty and a custom name that happens to equal
    // the fallback label ("Unnamed device" etc.) is preserved.
    setEditingDeviceName(device.customName ?? "");
  };

  const cancelEditingDevice = () => {
    setEditingDeviceId(null);
    setEditingDeviceName("");
    setDeviceError(null);
  };

  const handleSaveDeviceName = async (device: SettingsDevice) => {
    const trimmed = editingDeviceName.trim();
    const validationError = validateDeviceName(trimmed);
    if (validationError) {
      setDeviceError(validationError);
      return;
    }

    setIsSavingDeviceName(true);
    setDeviceError(null);

    try {
      const response = await fetch(`/api/settings/devices/${device.id}`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        // Empty input clears the custom name; server stores null and the
        // display label falls back via deviceDisplayLabel.
        body: JSON.stringify({ name: trimmed === "" ? null : trimmed }),
      });

      const data = await response.json();
      if (!response.ok || !data.device) {
        throw new Error(data.error || "Failed to rename device");
      }

      setDevices((current) =>
        current.map((item) =>
          item.id === device.id
            ? {
                ...item,
                displayName: deviceDisplayLabel(
                  data.device.deviceKey,
                  data.device.displayName
                ),
                customName: data.device.displayName ?? null,
              }
            : item
        )
      );
      setEditingDeviceId(null);
      setEditingDeviceName("");
    } catch (error) {
      setDeviceError(
        error instanceof Error ? error.message : "Failed to rename device"
      );
    } finally {
      setIsSavingDeviceName(false);
    }
  };

  const handleCopyCreatedToken = async () => {
    if (!createdToken) return;
    await navigator.clipboard.writeText(createdToken.token);
    // The raw token is shown once and only once. After the user has copied
    // it we drop it from React state so it no longer lives in the component
    // tree (and thus no longer in any DevTools / extension snapshot of it).
    // Users who haven't copied yet still have the value in the reveal panel
    // until they navigate away.
    setCreatedToken(null);
  };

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
        data.fallbackAuthUrl.startsWith("/")
      ) {
        router.push(data.fallbackAuthUrl);
        return;
      }

      if (!response.ok || !data.user) {
        throw new Error(data.error || "Failed to sync profile from GitHub");
      }

      const previousDisplayName = user?.displayName ?? "";
      setUser({
        id: data.user.id,
        username: data.user.username,
        displayName: data.user.displayName,
        displayNameCustom: data.user.displayNameCustom,
        avatarUrl: data.user.avatarUrl,
        email: data.user.email,
      });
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

      setUser({
        id: data.user.id,
        username: data.user.username,
        displayName: data.user.displayName,
        displayNameCustom: data.user.displayNameCustom,
        avatarUrl: data.user.avatarUrl,
        email: data.user.email,
      });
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

  if (isLoading) {
    return (
      <PageWrapper>
        <Navigation />
        <LoadingMain>
          <div style={{ color: "var(--service-text-muted)" }}>Loading...</div>
        </LoadingMain>
        <Footer />
      </PageWrapper>
    );
  }

  if (!user) {
    return null;
  }

  const trimmedDisplayNameInput = displayNameInput.trim();
  const nextDisplayNameCustom = trimmedDisplayNameInput !== "";
  const hasDisplayNameChanges =
    trimmedDisplayNameInput !== (user.displayName ?? "") ||
    nextDisplayNameCustom !== Boolean(user.displayNameCustom);

  return (
    <PageWrapper>
      <Navigation />

      <MainContent>
        <Title style={{ color: "var(--service-text)" }}>
          Settings
        </Title>

        <Section
          style={{ backgroundColor: "var(--service-surface)", borderColor: "var(--service-border)" }}
        >
          <SectionTitle style={{ color: "var(--service-text)" }}>
            Profile
          </SectionTitle>
          <ProfileRow>
            <ProfileWrapper>
              <AvatarImg
                src={avatarSrc(user.avatarUrl, user.username, 64)}
                alt={user.username}
                width={64}
                height={64}
              />
              <div>
                <ProfileText style={{ color: "var(--service-text)" }}>
                  {user.displayName || user.username}
                </ProfileText>
                <SmallText style={{ color: "var(--service-text-muted)" }}>
                  @{user.username}
                </SmallText>
                {user.email && (
                  <SmallText style={{ color: "var(--service-text-muted)" }}>
                    {user.email}
                  </SmallText>
                )}
              </div>
            </ProfileWrapper>
            <SecondaryButton
              type="button"
              onClick={handleSyncGitHubProfile}
              disabled={isSyncingProfile}
            >
              {isSyncingProfile ? "Syncing..." : "Sync from GitHub"}
            </SecondaryButton>
          </ProfileRow>
          {profileSyncMessage && (
            <SmallText
              role="status"
              style={{ color: "var(--color-success-fg)", marginTop: 12 }}
            >
              {profileSyncMessage}
            </SmallText>
          )}
          {profileSyncError && (
            <ErrorText
              role="alert"
              style={{ marginTop: 12, marginBottom: 0 }}
            >
              {profileSyncError}
            </ErrorText>
          )}
          <ProfileDisplayNameForm onSubmit={handleSaveDisplayName}>
            <FieldLabel
              htmlFor="profile-display-name"
              style={{ color: "var(--service-text)" }}
            >
              Display name
            </FieldLabel>
            <DeviceEditRow $columns={user.displayNameCustom ? 3 : 2}>
              <TextInput
                id="profile-display-name"
                value={displayNameInput}
                maxLength={DISPLAY_NAME_MAX_LENGTH}
                placeholder={user.username}
                disabled={isSavingDisplayName}
                onChange={(event) => {
                  setDisplayNameInput(event.target.value);
                  if (displayNameMessage) setDisplayNameMessage(null);
                  if (displayNameError) setDisplayNameError(null);
                }}
                onKeyDown={(event) => {
                  if (event.key === "Escape") {
                    setDisplayNameInput(user.displayName ?? "");
                    setDisplayNameMessage(null);
                    setDisplayNameError(null);
                  }
                }}
              />
              <PrimaryButton
                type="submit"
                disabled={isSavingDisplayName || !hasDisplayNameChanges}
              >
                {isSavingDisplayName ? "Saving..." : "Save"}
              </PrimaryButton>
              {user.displayNameCustom && (
                <SecondaryButton
                  type="button"
                  disabled={isSavingDisplayName}
                  onClick={handleResetDisplayName}
                >
                  Reset
                </SecondaryButton>
              )}
            </DeviceEditRow>
            {displayNameMessage && (
              <SmallText
                role="status"
                style={{ color: "var(--color-success-fg)", marginTop: 10 }}
              >
                {displayNameMessage}
              </SmallText>
            )}
            {displayNameError && (
              <ErrorText
                role="alert"
                style={{ marginTop: 10, marginBottom: 0 }}
              >
                {displayNameError}
              </ErrorText>
            )}
          </ProfileDisplayNameForm>
          <InfoBanner style={{ marginTop: 16 }}>
            Username and avatar sync from GitHub. Custom display names stay
            preserved across logins and GitHub syncs until reset.
          </InfoBanner>
        </Section>

        <Section
          style={{ backgroundColor: "var(--service-surface)", borderColor: "var(--service-border)" }}
        >
          <SectionTitle style={{ color: "var(--service-text)" }}>
            Timezone
          </SectionTitle>
          <Description style={{ color: "var(--service-text-muted)" }}>
            Renders the timestamps on profile pages — &ldquo;Updated&rdquo; and
            &ldquo;Joined&rdquo; — in the zone you pick, and is stored only in
            this browser. It does not move usage between days: which day a
            session counts toward is decided by the machine that scanned it,
            from that machine&rsquo;s own clock, so the contribution graph,
            daily totals, and the leaderboard are unaffected.
          </Description>

          <FieldLabel
            id="timezone-select-label"
            htmlFor="timezone-select"
            style={{ color: "var(--service-text)" }}
          >
            Display timezone
          </FieldLabel>
          <TimezoneSelect
            id="timezone-select"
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
        </Section>

        <Section
          style={{ backgroundColor: "var(--service-surface)", borderColor: "var(--service-border)" }}
        >
          <SectionTitle style={{ color: "var(--service-text)" }}>
            API Tokens
          </SectionTitle>
          <Description style={{ color: "var(--service-text-muted)" }}>
            Create a token for CI or use one generated by{" "}
            <CodeText
              style={{ backgroundColor: "var(--service-surface-muted)" }}
            >
              tokscale login
            </CodeText>{" "}
            from the CLI.
          </Description>

          <FieldLabel
            htmlFor="token-name"
            style={{ color: "var(--service-text)" }}
          >
            Token name
          </FieldLabel>
          <ActionRow>
            <TextInput
              id="token-name"
              value={tokenName}
              onChange={(event) => setTokenName(event.target.value)}
              maxLength={100}
            />
            <PrimaryButton
              type="button"
              disabled={isCreatingToken}
              onClick={handleCreateToken}
            >
              {isCreatingToken ? "Creating..." : "Create token"}
            </PrimaryButton>
          </ActionRow>

          {createTokenError && <ErrorText>{createTokenError}</ErrorText>}

          {createdToken && (
            <TokenReveal>
              <SmallText style={{ color: "var(--service-text)", fontWeight: 600 }}>
                Copy this token now. It will not be shown again.
              </SmallText>
              <TokenCodeRow>
                <TokenCode style={{ color: "var(--service-text)" }}>
                  {createdToken.token}
                </TokenCode>
                <SecondaryButton type="button" onClick={handleCopyCreatedToken}>
                  Copy
                </SecondaryButton>
              </TokenCodeRow>
            </TokenReveal>
          )}

          {tokens.length === 0 ? (
            <EmptyState style={{ color: "var(--service-text-muted)" }}>
              <EmptyIcon>
                <KeyIcon size={32} />
              </EmptyIcon>
              <p>No API tokens yet.</p>
              <EmptyText>
                Create one here or run{" "}
                <CodeText
                  style={{ backgroundColor: "var(--service-surface-muted)" }}
                >
                  tokscale login
                </CodeText>{" "}
                from the CLI.
              </EmptyText>
            </EmptyState>
          ) : (
            <TokenList>
              {tokens.map((token) => (
                <TokenItem
                  key={token.id}
                  style={{ backgroundColor: "var(--service-surface-muted)" }}
                >
                  <TokenInfo>
                    <IconWrapper>
                      <KeyIcon size={20} />
                    </IconWrapper>
                    <div>
                      <TokenName style={{ color: "var(--service-text)" }}>
                        {token.name}
                      </TokenName>
                      <SmallText style={{ color: "var(--service-text-muted)" }}>
                        Created {new Date(token.createdAt).toLocaleDateString()}
                        {token.lastUsedAt && (
                          <> - Last used {new Date(token.lastUsedAt).toLocaleDateString()}</>
                        )}
                      </SmallText>
                    </div>
                  </TokenInfo>
                  <DangerButton
                    onClick={() => handleRevokeToken(token.id)}
                  >
                    Revoke
                  </DangerButton>
                </TokenItem>
              ))}
            </TokenList>
          )}
        </Section>

        <Section
          style={{ backgroundColor: "var(--service-surface)", borderColor: "var(--service-border)" }}
        >
          <SectionTitle style={{ color: "var(--service-text)" }}>
            Devices
          </SectionTitle>
          <Description style={{ color: "var(--service-text-muted)" }}>
            Machines that have submitted usage data. Rename a device to tell
            your machines apart — the name is shown on your public profile.
          </Description>

          {deviceError && <ErrorText>{deviceError}</ErrorText>}

          {devices.length === 0 ? (
            <EmptyState style={{ color: "var(--service-text-muted)" }}>
              <p>No devices yet.</p>
              <EmptyText>
                Run{" "}
                <CodeText
                  style={{ backgroundColor: "var(--service-surface-muted)" }}
                >
                  bunx tokscale submit
                </CodeText>{" "}
                to register this machine.
              </EmptyText>
            </EmptyState>
          ) : (
            <TokenList>
              {devices.map((device) => (
                <TokenItem
                  key={device.id}
                  style={{ backgroundColor: "var(--service-surface-muted)" }}
                >
                  {editingDeviceId === device.id ? (
                    <DeviceEditRow>
                      <TextInput
                        aria-label="Device name"
                        value={editingDeviceName}
                        maxLength={DEVICE_NAME_MAX_LENGTH}
                        placeholder="Device name (empty to reset)"
                        autoFocus
                        disabled={isSavingDeviceName}
                        onChange={(event) =>
                          setEditingDeviceName(event.target.value)
                        }
                        onKeyDown={(event) => {
                          if (event.key === "Enter") {
                            event.preventDefault();
                            handleSaveDeviceName(device);
                          } else if (event.key === "Escape") {
                            cancelEditingDevice();
                          }
                        }}
                      />
                      <PrimaryButton
                        type="button"
                        disabled={isSavingDeviceName}
                        onClick={() => handleSaveDeviceName(device)}
                      >
                        {isSavingDeviceName ? "Saving..." : "Save"}
                      </PrimaryButton>
                      <SecondaryButton
                        type="button"
                        disabled={isSavingDeviceName}
                        onClick={cancelEditingDevice}
                      >
                        Cancel
                      </SecondaryButton>
                    </DeviceEditRow>
                  ) : (
                    <>
                      <TokenInfo>
                        <div>
                          <TokenName style={{ color: "var(--service-text)" }}>
                            {device.displayName}
                          </TokenName>
                          <SmallText style={{ color: "var(--service-text-muted)" }}>
                            {formatNumber(device.totalTokens)} tokens
                            {" · "}
                            {formatCurrency(device.totalCost)}
                            {" · "}
                            {device.activeDays} active{" "}
                            {device.activeDays === 1 ? "day" : "days"}
                            {" · "}
                            Last submit {formatRelativeTime(device.lastSubmittedAt)}
                          </SmallText>
                        </div>
                      </TokenInfo>
                      <SecondaryButton
                        type="button"
                        onClick={() => startEditingDevice(device)}
                      >
                        Rename
                      </SecondaryButton>
                    </>
                  )}
                </TokenItem>
              ))}
            </TokenList>
          )}
        </Section>

        <HiddenUsageSection />

        <DangerSection
          style={{ backgroundColor: "var(--service-surface)" }}
        >
          <DangerSectionTitle>
            Danger Zone
          </DangerSectionTitle>

          <DangerActionRow>
            <DangerActionInfo>
              <DangerActionTitle>Delete submitted data</DangerActionTitle>
              <DangerActionDescription>
                Remove all leaderboard entries, profile stats, and usage
                history. Your account and API tokens stay active.
              </DangerActionDescription>
            </DangerActionInfo>
            <DangerActionButton onClick={() => setDangerAction("delete-data")}>
              Delete data
            </DangerActionButton>
          </DangerActionRow>

          <DangerActionRow>
            <DangerActionInfo>
              <DangerActionTitle>Delete account</DangerActionTitle>
              <DangerActionDescription>
                Permanently delete your account and all associated data. This
                action is irreversible.
              </DangerActionDescription>
            </DangerActionInfo>
            <DangerActionButton onClick={() => setDangerAction("delete-account")}>
              Delete account
            </DangerActionButton>
          </DangerActionRow>
        </DangerSection>

      </MainContent>

      <Footer />

      {dangerAction && (
        <DangerConfirmationModal
          action={dangerAction}
          onClose={() => setDangerAction(null)}
          onSuccess={handleDangerSuccess}
        />
      )}
    </PageWrapper>
  );
}
