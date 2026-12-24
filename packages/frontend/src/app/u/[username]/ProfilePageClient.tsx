"use client";

import { useId, useMemo, useState } from "react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import styled, { css } from "styled-components";
import { Navigation } from "@/components/layout/Navigation";
import { PublicFooter } from "@/components/layout/PublicFooter";
import {
  DateApplyButton,
  DateInput,
  DateSeparator,
} from "@/components/leaderboard/RankingUI";
import {
  DEFAULT_MODEL_RANK_BY,
  MODEL_RANK_BY_STORAGE_KEY,
  ModelIdentity,
  ModelRankToggle,
  createContributionRangeOptions,
  getContributionDayForDate,
  getDefaultContributionDate,
  getFavoriteModel,
  isModelRankBy,
  ProfileContributionBreakdown,
  ProfileContributionGraph,
  ProfileDevices,
  ProfileModels,
  ProfileOverview,
  ProfileTabBar,
  ProfileUsageChart,
  ProfileWrappedBanner,
  reconcileContributionSelectionRange,
  resolveContributionRange,
  resolveContributionSelectedDate,
  TokenBreakdown,
  type ModelRankBy,
  type ModelUsage,
  type ProfileDevice,
  type ProfileStatsData,
  type ProfileTab,
  type ProfileContributionView,
  type ProfileUser,
  type RankedModelUsage,
} from "@/components/profile";
import { formatDateRange } from "@/components/explore/format";
import type { DailyContribution } from "@/lib/types";
import { useSettings } from "@/lib/useSettings";
import { resolveEffectiveTimeZone } from "@/lib/timezone";
import { formatCurrency, formatNumber } from "@/lib/utils";
import type { ModerationNotice } from "@/lib/moderation/notice";

import { parseProfileCustomRange } from "@/lib/profileCustomRange";
import {
  PROFILE_PERIODS,
  PROFILE_PERIOD_LABELS,
  profilePeriodSearch,
  type ProfilePeriod,
  type ReportDateRange,
} from "@/lib/reportingPeriods";

export interface ProfileData {
  user: {
    id: string;
    username: string;
    displayName: string | null;
    avatarUrl: string | null;
    createdAt: string;
    rank: number | null;
    rankDateRange?: { start: string; end: string } | null;
  };
  stats: {
    totalTokens: number;
    totalCost: number;
    inputTokens: number;
    outputTokens: number;
    cacheReadTokens: number;
    cacheWriteTokens: number;
    reasoningTokens?: number;
    submissionCount: number;
    periodSubmissionCount?: number | null;
    submissionTrackingStartDate?: string | null;
    activeDays: number;
    sessionCount: number;
  };
  dateRange: {
    start: string | null;
    end: string | null;
  };
  chartRange?: {
    start: string | null;
    end: string | null;
  };
  updatedAt: string | null;
  clients: string[];
  models: string[];
  mcpServers?: string[];
  /** True once any accepted submission carried a backfill provenance tag. */
  hasBackfill?: boolean;
  modelUsage?: ModelUsage[];
  /** Usage the owner hid by client or model; counted in every total, never named. */
  hiddenUsage?: { tokens: number; cost: number };
  contributions: DailyContribution[];
  period?: ProfilePeriod;
}

// Both branches already end on or after the newest submitted date: the server
// anchors every window to it, so `chartRange.end` and the period `apiRange.end`
// it also fills are both that anchor. Nothing here may depend on the viewer's
// clock — contribution dates are calendar buckets the submitting machine
// already resolved.
function getProfileChartRange(
  period: ProfilePeriod,
  apiRange: ProfileData["dateRange"],
  chartRange: ProfileData["chartRange"],
): { start: string | null; end: string | null } {
  return period === "all" ? (chartRange ?? apiRange) : apiRange;
}

interface ProfilePageClientProps {
  initialData: ProfileData;
  initialDevices?: ProfileDevice[];
  username: string;
  /**
   * Populated for every viewer of a hidden account, not just its owner. The
   * server resolves this outside the cached public payload and picks the
   * wording by audience, so the component renders whatever it is handed
   * without deciding who may see it — see lib/moderation/notice.ts.
   */
  moderationNotice?: ModerationNotice | null;
}

const EARLY_ADOPTERS = ["code-yeongyu", "gtg7784", "qodot"];

/**
 * Amber for the two cases the account holder may want to contest, neutral blue
 * when the cause is our own data problem — that one is informational, and
 * dressing it as a warning would imply they did something wrong. The colour
 * carries the same meaning to a visitor, who is reading the same decision.
 */
const ModerationNoticeBanner = styled.div<{ $tone: ModerationNotice["tone"] }>`
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin-bottom: 20px;
  padding: 16px 18px;
  border: 1px solid
    ${({ $tone }) =>
      $tone === "our-fault" ? "rgba(47, 143, 255, 0.4)" : "rgba(217, 119, 6, 0.45)"};
  border-radius: 10px;
  background: ${({ $tone }) =>
    $tone === "our-fault" ? "rgba(47, 143, 255, 0.09)" : "rgba(217, 119, 6, 0.09)"};

  strong {
    color: var(--service-text);
    font-size: 0.9375rem;
    font-weight: 600;
  }

  span {
    color: var(--service-text-muted);
    font-size: 0.875rem;
    line-height: 1.6;
  }
`;

export default function ProfilePageClient({
  initialData,
  initialDevices,
  username,
  moderationNotice,
}: ProfilePageClientProps) {
  const [activeTab, setActiveTab] = useState<ProfileTab>("activity");
  const [contributionView, setContributionView] =
    useState<ProfileContributionView>("2d");
  const {
    paletteName: contributionPalette,
    setPalette: setContributionPalette,
    timezone: timezonePreference,
    mounted,
  } = useSettings();
  const contributionBreakdownId = useId();
  const data = initialData;
  const period = data.period ?? "all";
  const customRange =
    period === "custom" && data.dateRange.start && data.dateRange.end
      ? { start: data.dateRange.start, end: data.dateRange.end }
      : null;
  // Absolute instants ("Updated", "Joined") render in the viewer's display
  // timezone; calendar-day buckets never do — see resolveEffectiveTimeZone.
  // UTC before mount so the first client render matches the server markup.
  const effectiveTimeZone = mounted
    ? resolveEffectiveTimeZone(timezonePreference)
    : "UTC";
  const rollingChartRange = useMemo(
    () => getProfileChartRange(period, data.dateRange, data.chartRange),
    [period, data.chartRange, data.dateRange],
  );
  const contributionRangeOptions = useMemo(
    () =>
      period === "all"
        ? createContributionRangeOptions(
            data.contributions,
            rollingChartRange.start,
            rollingChartRange.end,
          )
        : [],
    [data.contributions, period, rollingChartRange],
  );
  const [contributionRangeValue, setContributionRangeValue] =
    useState("recent");
  const selectedContributionRange = useMemo(
    () =>
      resolveContributionRange(
        contributionRangeOptions,
        contributionRangeValue,
      ),
    [contributionRangeOptions, contributionRangeValue],
  );
  const chartRange = useMemo(
    () =>
      selectedContributionRange
        ? {
            start: selectedContributionRange.startDate,
            end: selectedContributionRange.endDate,
          }
        : rollingChartRange,
    [rollingChartRange, selectedContributionRange],
  );
  const contributionSelectionEnd = useMemo(() => {
    if (!chartRange.end || !rollingChartRange.end) return chartRange.end;
    return chartRange.end > rollingChartRange.end
      ? rollingChartRange.end
      : chartRange.end;
  }, [chartRange.end, rollingChartRange.end]);
  const contributionRangeIdentity = `${chartRange.start ?? ""}:${chartRange.end ?? ""}`;
  const [contributionSelection, setContributionSelection] = useState<{
    date: string | null;
    rangeIdentity: string;
  }>(() => ({ date: null, rangeIdentity: contributionRangeIdentity }));
  const reconciledContributionSelection = reconcileContributionSelectionRange(
    contributionSelection,
    contributionRangeIdentity,
  );
  if (reconciledContributionSelection !== contributionSelection) {
    setContributionSelection(reconciledContributionSelection);
  }
  const defaultContributionDate = useMemo(
    () =>
      getDefaultContributionDate(
        data.contributions,
        chartRange.start,
        contributionSelectionEnd,
      ),
    [data.contributions, chartRange.start, contributionSelectionEnd],
  );
  const selectedContributionDate = resolveContributionSelectedDate(
    reconciledContributionSelection,
    contributionRangeIdentity,
    defaultContributionDate,
  );
  const selectedContributionDay = useMemo(
    () =>
      getContributionDayForDate(data.contributions, selectedContributionDate),
    [data.contributions, selectedContributionDate],
  );

  const user: ProfileUser = useMemo(
    () => ({
      username: data.user.username,
      displayName: data.user.displayName,
      avatarUrl: data.user.avatarUrl,
      createdAt: data.user.createdAt,
      rank: data.user.rank,
      rankDateRange: data.user.rankDateRange,
    }),
    [data.user],
  );

  const stats: ProfileStatsData = useMemo(
    () => ({
      totalTokens: data.stats.totalTokens,
      totalCost: data.stats.totalCost,
      inputTokens: data.stats.inputTokens,
      outputTokens: data.stats.outputTokens,
      cacheReadTokens: data.stats.cacheReadTokens,
      cacheWriteTokens: data.stats.cacheWriteTokens,
      reasoningTokens: data.stats.reasoningTokens ?? 0,
      activeDays: data.stats.activeDays,
      submissionCount: data.stats.submissionCount,
      periodSubmissionCount: data.stats.periodSubmissionCount,
      submissionTrackingStartDate: data.stats.submissionTrackingStartDate,
      sessionCount: data.stats.sessionCount,
    }),
    [data.stats],
  );

  // Resolved after mount so SSR and first client paint match (no hydration
  // mismatch), while persisting the user's choice across period switches.
  const [storedModelRankBy, setStoredModelRankBy] =
    useState<ModelRankBy | null>(() => {
      if (typeof window === "undefined") return null;
      try {
        const stored = window.localStorage.getItem(MODEL_RANK_BY_STORAGE_KEY);
        return isModelRankBy(stored) ? stored : null;
      } catch {
        return null;
      }
    });
  const modelRankBy: ModelRankBy =
    mounted && storedModelRankBy ? storedModelRankBy : DEFAULT_MODEL_RANK_BY;
  const commitModelRankBy = (next: ModelRankBy) => {
    setStoredModelRankBy(next);
    try {
      window.localStorage.setItem(MODEL_RANK_BY_STORAGE_KEY, next);
    } catch {
      // Ignore persistence failures; the in-memory choice still applies.
    }
  };

  const favoriteModel = useMemo(
    () => getFavoriteModel(data.modelUsage, modelRankBy),
    [data.modelUsage, modelRankBy],
  );

  const showResubmitBanner =
    EARLY_ADOPTERS.includes(data.user.username) &&
    data.stats.submissionCount === 1;

  return (
    <PageContainer>
      <Navigation />

      <MainContent id="main-content">
        <ContentWrapper>
          {moderationNotice && (
            <ModerationNoticeBanner role="status" $tone={moderationNotice.tone}>
              <strong>{moderationNotice.title}</strong>
              <span>{moderationNotice.message}</span>
            </ModerationNoticeBanner>
          )}

          {showResubmitBanner && (
            <UpdateNotice role="status">
              <strong>Fresh detail is available.</strong> Re-submit with{" "}
              <code>bunx tokscale submit</code> to add daily model breakdowns.
            </UpdateNotice>
          )}

          <ProfileOverview
            user={user}
            stats={stats}
            lastUpdated={data.updatedAt ?? undefined}
            period={period}
            timeZone={effectiveTimeZone}
          />

          {data.hasBackfill && (
            <BackfillBadge
              role="note"
              title="Totals include usage imported from a third-party export via `tokscale import`, not only locally-scanned CLI sessions."
            >
              includes imported history
            </BackfillBadge>
          )}

          <ProfileWrappedBanner username={user.username} />

          <ViewControls aria-label="Profile data views">
            <TabsScroller>
              <ProfileTabBar activeTab={activeTab} onTabChange={setActiveTab} />
            </TabsScroller>
            <ProfilePeriodSelector
              // Remount per loaded window so the form never shows stale drafts.
              key={profilePeriodSearch(period, customRange)}
              username={username}
              current={period}
              customRange={customRange}
            />
          </ViewControls>

          {activeTab === "activity" && (
            <TabPanel
              role="tabpanel"
              id="tabpanel-activity"
              aria-labelledby="tab-activity"
            >
              {data.contributions.length > 0 ? (
                <ActivityDashboardGrid>
                  <ContributionColumn>
                    <ContributionArea>
                      <ProfileContributionGraph
                        breakdownId={contributionBreakdownId}
                        contributions={data.contributions}
                        onPaletteChange={setContributionPalette}
                        onRangeChange={setContributionRangeValue}
                        onSelectedDateChange={(date) => {
                          if (date) {
                            setContributionSelection({
                              date,
                              rangeIdentity: contributionRangeIdentity,
                            });
                          }
                        }}
                        onViewChange={setContributionView}
                        paletteName={contributionPalette}
                        persistentSelection
                        rangeStart={chartRange.start}
                        rangeEnd={chartRange.end}
                        rangeOptions={contributionRangeOptions}
                        rangeValue={selectedContributionRange?.value}
                        selectableRangeEnd={contributionSelectionEnd}
                        selectedDate={selectedContributionDate}
                        showBreakdown={false}
                        view={contributionView}
                        description={
                          period === "all"
                            ? selectedContributionRange?.value === "recent"
                              ? "Daily contribution density across the latest 12 months."
                              : `Daily contribution density across ${selectedContributionRange?.label ?? "the selected year"}.`
                            : period === "month"
                              ? "Daily contribution density across the last 30 days."
                              : period === "week"
                                ? "Daily contribution density across the last 7 days."
                                : customRange
                                  ? `Daily contribution density for ${formatDateRange(customRange.start, customRange.end)}.`
                                  : `Daily contribution density for ${PROFILE_PERIOD_LABELS[period].toLowerCase()} (UTC).`
                        }
                      />
                    </ContributionArea>
                    {selectedContributionDay && (
                      <BreakdownArea>
                        <ProfileContributionBreakdown
                          day={selectedContributionDay}
                          id={contributionBreakdownId}
                          paletteName={contributionPalette}
                        />
                      </BreakdownArea>
                    )}
                  </ContributionColumn>
                  <UsageColumn>
                    <UsageArea>
                      <ProfileUsageChart
                        contributions={data.contributions}
                        averageWindowDays={period === "all" ? 30 : 7}
                        rangeStart={rollingChartRange.start}
                        rangeEnd={rollingChartRange.end}
                        description={
                          period === "all"
                            ? "Model activity for the latest 12 months, grouped by provider."
                            : period === "month"
                              ? "Model activity for the last 30 days, grouped by provider."
                              : period === "week"
                                ? "Model activity for the last 7 days, grouped by provider."
                                : customRange
                                  ? `Model activity for ${formatDateRange(customRange.start, customRange.end)}, grouped by provider.`
                                  : `Model activity for ${PROFILE_PERIOD_LABELS[period].toLowerCase()} (UTC), grouped by provider.`
                        }
                      />
                    </UsageArea>
                    <DetailsArea>
                      <ProfileInsights
                        stats={stats}
                        favoriteModel={favoriteModel}
                        modelRankBy={modelRankBy}
                        onModelRankByChange={commitModelRankBy}
                        clients={data.clients}
                        models={data.models}
                        mcpServers={data.mcpServers ?? []}
                        period={period}
                        customRange={customRange}
                      />
                    </DetailsArea>
                    <TokenArea>
                      <TokenBreakdown stats={stats} />
                    </TokenArea>
                  </UsageColumn>
                </ActivityDashboardGrid>
              ) : (
                <EmptyState>
                  <EmptyTitle>No usage history yet</EmptyTitle>
                  <EmptyCopy>
                    Daily activity will appear after the next Tokscale
                    submission.
                  </EmptyCopy>
                </EmptyState>
              )}
            </TabPanel>
          )}

          {activeTab === "models" && (
            <TabPanel
              role="tabpanel"
              id="tabpanel-models"
              aria-labelledby="tab-models"
            >
              <ProfileModels
                models={data.models}
                modelUsage={data.modelUsage}
                hiddenUsage={data.hiddenUsage}
                rankBy={modelRankBy}
                onRankByChange={commitModelRankBy}
              />
            </TabPanel>
          )}

          <ProfileDevices devices={initialDevices ?? []} />
        </ContentWrapper>
      </MainContent>

      <PublicFooter />
    </PageContainer>
  );
}

function formatFavoriteModelMeta(
  favoriteModel: RankedModelUsage,
  rankBy: ModelRankBy,
): { text: string; title: string } {
  const shareText =
    favoriteModel.share != null ? `${favoriteModel.share.toFixed(1)}%` : null;

  if (rankBy === "tokens") {
    const compact = `${formatNumber(favoriteModel.tokens)} tokens`;
    const exact = `${favoriteModel.tokens.toLocaleString("en-US")} tokens`;
    return {
      text: shareText ? `${compact} · ${shareText}` : compact,
      title: shareText ? `${exact} (${shareText} of tokens)` : exact,
    };
  }

  const compact = formatCurrency(favoriteModel.cost);
  const exact = favoriteModel.cost.toLocaleString("en-US", {
    style: "currency",
    currency: "USD",
  });
  return {
    text: shareText ? `${compact} · ${shareText}` : compact,
    title: shareText ? `${exact} (${shareText} of cost)` : exact,
  };
}

function ProfileInsights({
  stats,
  favoriteModel,
  modelRankBy,
  onModelRankByChange,
  clients,
  models,
  mcpServers,
  period,
  customRange,
}: {
  stats: ProfileStatsData;
  favoriteModel: RankedModelUsage | null;
  modelRankBy: ModelRankBy;
  onModelRankByChange: (next: ModelRankBy) => void;
  clients: string[];
  models: string[];
  mcpServers: string[];
  period: ProfilePeriod;
  customRange: ReportDateRange | null;
}) {
  const rangeLabel =
    period === "all" ? "1y" : PROFILE_PERIOD_LABELS[period];
  const favoriteMeta = favoriteModel
    ? formatFavoriteModelMeta(favoriteModel, modelRankBy)
    : null;
  const secondaryInsights = [
    period === "all"
      ? {
          label: "Sessions (all-time)",
          value: stats.sessionCount
            ? stats.sessionCount.toLocaleString("en-US")
            : "Not available",
        }
      : {
          label: "Selected range",
          value: customRange
            ? formatDateRange(customRange.start, customRange.end)
            : period === "month"
              ? "Last 30 days"
              : period === "week"
                ? "Last 7 days"
                : `${rangeLabel} (UTC)`,
        },
    {
      label: period === "all" ? "Models (latest)" : `Models (${rangeLabel})`,
      value: models
        .filter((model) => model !== "<synthetic>")
        .length.toLocaleString("en-US"),
    },
  ];

  return (
    <InsightsPanel aria-labelledby="profile-insights-title">
      <InsightsHeader>
        <InsightsHeadingGroup>
          <InsightsTitle id="profile-insights-title">Usage details</InsightsTitle>
          <InsightsDescription>Scope is shown for each fact.</InsightsDescription>
        </InsightsHeadingGroup>
        {favoriteModel && (
          <ModelRankToggle
            label="Rank by"
            ariaLabel="Rank favorite model by"
            value={modelRankBy}
            onChange={onModelRankByChange}
          />
        )}
      </InsightsHeader>

      <InsightsGrid>
        <InsightItem>
          <InsightLabel>{`Favorite model (${rangeLabel})`}</InsightLabel>
          {favoriteModel ? (
            <>
              <InsightValue title={favoriteModel.model}>
                <FavoriteModelIdentity model={favoriteModel.model} emphasize />
              </InsightValue>
              {favoriteMeta && (
                <InsightMeta title={favoriteMeta.title}>
                  {favoriteMeta.text}
                </InsightMeta>
              )}
            </>
          ) : (
            <InsightValue title="Not available">Not available</InsightValue>
          )}
        </InsightItem>
        {secondaryInsights.map((item) => (
          <InsightItem key={item.label}>
            <InsightLabel>{item.label}</InsightLabel>
            <InsightValue title={item.value}>{item.value}</InsightValue>
          </InsightItem>
        ))}
      </InsightsGrid>

      {clients.length > 0 && (
        <MetadataList
          label={
            period === "all"
              ? "Providers (latest)"
              : `Providers (${rangeLabel})`
          }
          items={clients}
        />
      )}
      {mcpServers.length > 0 && (
        <MetadataList label="MCP servers (latest)" items={mcpServers} />
      )}
    </InsightsPanel>
  );
}

function MetadataList({ label, items }: { label: string; items: string[] }) {
  return (
    <MetadataRow>
      <MetadataLabel>{label}</MetadataLabel>
      <MetadataItems role="list" aria-label={label}>
        {items.map((item) => (
          <MetadataChip role="listitem" key={item} title={item}>
            {item}
          </MetadataChip>
        ))}
      </MetadataItems>
    </MetadataRow>
  );
}

const PRESET_PERIOD_OPTIONS = PROFILE_PERIODS.filter(
  (value) => value !== "custom",
).map((value) => ({ value, label: PROFILE_PERIOD_LABELS[value] }));

function buildProfilePeriodHref(
  username: string,
  period: ProfilePeriod,
  customRange?: ReportDateRange | null,
): string {
  return `/u/${encodeURIComponent(username)}${profilePeriodSearch(period, customRange)}`;
}

export function ProfilePeriodSelector({
  username,
  current,
  customRange,
}: {
  username: string;
  current: ProfilePeriod;
  customRange: ReportDateRange | null;
}) {
  const router = useRouter();
  const customFormId = useId();
  const customErrorId = useId();
  const [isCustomOpen, setIsCustomOpen] = useState(current === "custom");
  const [from, setFrom] = useState(customRange?.start ?? "");
  const [to, setTo] = useState(customRange?.end ?? "");
  const draft = parseProfileCustomRange(from, to);

  return (
    <PeriodControls>
      <PeriodSelectorContainer aria-label="Usage range">
        {PRESET_PERIOD_OPTIONS.map((option) => {
          const isActive = current === option.value;
          return (
            <PeriodLink
              key={option.value}
              href={buildProfilePeriodHref(username, option.value)}
              prefetch={false}
              $active={isActive}
              aria-current={isActive ? "page" : undefined}
            >
              {option.label}
            </PeriodLink>
          );
        })}
        <PeriodButton
          type="button"
          $active={current === "custom"}
          aria-current={current === "custom" ? "page" : undefined}
          aria-expanded={isCustomOpen}
          aria-controls={isCustomOpen ? customFormId : undefined}
          onClick={() => setIsCustomOpen((open) => !open)}
        >
          {PROFILE_PERIOD_LABELS.custom}
        </PeriodButton>
      </PeriodSelectorContainer>
      {isCustomOpen && (
        <CustomRangeForm
          id={customFormId}
          aria-label="Custom usage range"
          onSubmit={(event) => {
            event.preventDefault();
            if (draft.range) {
              router.push(
                buildProfilePeriodHref(username, "custom", draft.range),
              );
            }
          }}
        >
          <DateInput
            type="date"
            name="profile-from"
            aria-label="Start date"
            value={from}
            max={to || undefined}
            aria-invalid={draft.error ? true : undefined}
            aria-describedby={draft.error ? customErrorId : undefined}
            onChange={(event) => setFrom(event.target.value)}
          />
          <DateSeparator>~</DateSeparator>
          <DateInput
            type="date"
            name="profile-to"
            aria-label="End date"
            value={to}
            min={from || undefined}
            aria-invalid={draft.error ? true : undefined}
            aria-describedby={draft.error ? customErrorId : undefined}
            onChange={(event) => setTo(event.target.value)}
          />
          <DateApplyButton type="submit" disabled={!draft.range}>
            Apply
          </DateApplyButton>
          {draft.error && (
            <CustomRangeError id={customErrorId} role="alert">
              {draft.error}
            </CustomRangeError>
          )}
        </CustomRangeForm>
      )}
    </PeriodControls>
  );
}

const PageContainer = styled.div`
  isolation: isolate;
  color-scheme: dark;
  min-height: 100dvh;
  display: flex;
  flex-direction: column;
  background: var(--v2-glow) center top / 100% 720px no-repeat var(--service-canvas);
  color: var(--service-text);
`;

const MainContent = styled.main`
  width: 100%;
  max-width: 1500px;
  flex: 1;
  margin: 0 auto;
  padding: 96px 32px 40px;

  @media (max-width: 520px) {
    padding-right: 16px;
    padding-left: 16px;
    padding-top: 88px;
    padding-bottom: 40px;
  }
`;

const ContentWrapper = styled.div`
  display: flex;
  flex-direction: column;
  gap: 20px;
`;

const UpdateNotice = styled.p`
  margin: 0;
  padding: 10px 12px;
  border: 1px solid color-mix(in srgb, #f4b740 28%, transparent);
  border-radius: 8px;
  background: color-mix(in srgb, #f4b740 9%, transparent);
  color: #f4d38a;
  font-size: 16px;
  line-height: 24px;

  code {
    padding: 2px 5px;
    border-radius: 4px;
    background: color-mix(in srgb, #f4b740 12%, transparent);
    color: inherit;
    font-size: 0.8125rem;
  }

  @media (min-width: 640px) {
    font-size: 14px;
    line-height: 20px;
  }
`;

const BackfillBadge = styled.span`
  align-self: flex-start;
  padding: 3px 10px;
  border: 1px solid color-mix(in srgb, var(--service-text) 18%, transparent);
  border-radius: 999px;
  background: color-mix(in srgb, var(--service-text) 6%, transparent);
  color: color-mix(in srgb, var(--service-text) 72%, transparent);
  font-size: 12px;
  line-height: 18px;
`;

const ViewControls = styled.div`
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  min-width: 0;

  @media (max-width: 560px) {
    align-items: flex-start;
    flex-direction: column;
  }
`;

const TabsScroller = styled.div`
  max-width: 100%;
  min-width: 0;
  overflow-x: auto;
  scrollbar-width: none;

  &::-webkit-scrollbar {
    display: none;
  }
`;

const PeriodSelectorContainer = styled.nav`
  display: inline-flex;
  max-width: 100%;
  flex-wrap: wrap;
  flex: 0 0 auto;
  align-items: center;
  gap: 2px;
  padding: 2px;
  border: 1px solid var(--service-border);
  border-radius: 10px;
  background: var(--service-surface-muted);
`;

const PeriodControls = styled.div`
  display: flex;
  max-width: 100%;
  flex-direction: column;
  align-items: flex-end;
  gap: 8px;

  @media (max-width: 560px) {
    align-items: flex-start;
  }
`;

const CustomRangeForm = styled.form`
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
`;

const CustomRangeError = styled.p`
  flex-basis: 100%;
  margin: 0;
  color: #ff8c85;
  font-size: 13px;
`;

const periodOptionStyles = css<{ $active: boolean }>`
  position: relative;
  display: inline-flex;
  min-width: 44px;
  height: 28px;
  align-items: center;
  justify-content: center;
  padding: 0 10px;
  border-radius: 7px;
  background: ${({ $active }) =>
    $active ? "var(--service-surface)" : "transparent"};
  color: ${({ $active }) =>
    $active ? "var(--service-text)" : "var(--service-text-muted)"};
  font-size: 13px;
  font-weight: 500;
  text-decoration: none;
  white-space: nowrap;

  &:hover {
    color: var(--service-text);
  }

  &:focus-visible {
    outline: 2px solid var(--service-focus);
    outline-offset: 2px;
  }

  @media (pointer: coarse) {
    &::after {
      position: absolute;
      inset: 50% auto auto 50%;
      width: max(100%, 48px);
      height: max(100%, 48px);
      content: "";
      transform: translate(-50%, -50%);
    }
  }
`;

const PeriodLink = styled(Link)<{ $active: boolean }>`
  ${periodOptionStyles}
`;

const PeriodButton = styled.button<{ $active: boolean }>`
  ${periodOptionStyles}
  border: 0;
  font-family: inherit;
  cursor: pointer;
`;

const TabPanel = styled.section`
  min-width: 0;
`;

const ActivityDashboardGrid = styled.div`
  display: grid;
  min-width: 0;
  gap: 14px;

  @media (min-width: 1360px) {
    grid-template-columns: minmax(650px, 1fr) minmax(0, 1.2fr);
    align-items: start;
  }
`;

const DashboardArea = styled.div`
  min-width: 0;
`;

const DashboardColumn = styled.div`
  display: grid;
  min-width: 0;
  gap: 14px;
  align-content: start;
`;

const ContributionColumn = styled(DashboardColumn)``;

const UsageColumn = styled(DashboardColumn)``;

const UsageArea = styled(DashboardArea)``;

const ContributionArea = styled(DashboardArea)``;

const BreakdownArea = styled(DashboardArea)``;

const DetailsArea = styled(DashboardArea)``;

const TokenArea = styled(DashboardArea)``;

const EmptyState = styled.div`
  padding: 40px 24px;
  border: 1px solid var(--service-border);
  border-radius: 12px;
  text-align: center;
`;

const EmptyTitle = styled.h2`
  margin: 0;
  color: var(--service-text);
  font-size: 18px;
  font-weight: 500;
`;

const EmptyCopy = styled.p`
  max-width: 42ch;
  margin: 8px auto 0;
  color: var(--service-text-muted);
  font-size: 16px;
  line-height: 24px;

  @media (min-width: 640px) {
    font-size: 14px;
    line-height: 20px;
  }
`;

const InsightsPanel = styled.section`
  overflow: hidden;
  border: 1px solid var(--service-border);
  border-radius: 12px;
  background: var(--service-surface);
  container-type: inline-size;
`;

const InsightsHeader = styled.div`
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px 16px;
  padding: 0.875rem 1rem;
  border-bottom: 1px solid var(--service-border);

  @container (max-width: 28rem) {
    align-items: flex-start;
    flex-direction: column;
    gap: 10px;
  }
`;

const InsightsHeadingGroup = styled.div`
  min-width: 0;
`;

const InsightsTitle = styled.h2`
  margin: 0;
  color: var(--service-text);
  font-size: 0.9375rem;
  font-weight: 600;
  letter-spacing: -0.01em;
`;

const InsightsDescription = styled.p`
  margin: 0.25rem 0 0;
  color: var(--service-text-muted);
  font-size: 0.8125rem;
  line-height: 1.45;
`;

const InsightsGrid = styled.dl`
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  margin: 0;
  padding: 0 16px;

  @container (min-width: 42rem) {
    grid-template-columns: repeat(3, minmax(0, 1fr));
  }
`;

const InsightItem = styled.div`
  min-width: 0;
  padding: 14px 0;
  border-top: 1px solid var(--service-border);

  &:first-child {
    grid-column: 1 / -1;
    border-top: 0;
  }

  &:nth-child(2) {
    padding-right: 14px;
  }

  &:nth-child(3) {
    padding-left: 14px;
    border-left: 1px solid var(--service-border);
  }

  @container (min-width: 42rem) {
    padding: 14px;
    border-top: 0;
    border-left: 1px solid var(--service-border);

    &:first-child {
      grid-column: auto;
      padding-left: 0;
      border-left: 0;
    }

    &:nth-child(2) {
      padding-right: 14px;
    }

    &:nth-child(3) {
      padding-left: 14px;
      padding-right: 0;
    }
  }
`;

const InsightLabel = styled.dt`
  overflow: hidden;
  color: var(--service-text);
  font-size: 13px;
  font-weight: 500;
  text-overflow: ellipsis;
  white-space: nowrap;
`;

const InsightValue = styled.dd`
  overflow: hidden;
  margin: 4px 0 0;
  color: var(--service-text-muted);
  font-size: 16px;
  font-variant-numeric: tabular-nums;
  text-overflow: ellipsis;
  white-space: nowrap;

  @media (min-width: 640px) {
    font-size: 14px;
  }
`;

const FavoriteModelIdentity = styled(ModelIdentity)`
  gap: 0.4375rem;
`;

const InsightMeta = styled.dd`
  overflow: hidden;
  margin: 2px 0 0;
  color: var(--service-text-muted);
  font-size: 12px;
  font-variant-numeric: tabular-nums;
  text-overflow: ellipsis;
  white-space: nowrap;
`;

const MetadataRow = styled.div`
  display: grid;
  grid-template-columns: 96px minmax(0, 1fr);
  gap: 12px;
  align-items: start;
  padding: 10px 16px;
  border-top: 1px solid var(--service-border);

  @container (max-width: 28rem) {
    grid-template-columns: 1fr;
    gap: 8px;
  }
`;

const MetadataLabel = styled.span`
  padding-top: 4px;
  color: var(--service-text);
  font-size: 13px;
  font-weight: 500;
`;

const MetadataItems = styled.div`
  display: flex;
  min-width: 0;
  flex-wrap: wrap;
  gap: 6px;
`;

const MetadataChip = styled.span`
  max-width: 180px;
  overflow: hidden;
  padding: 3px 8px;
  border-radius: 999px;
  background: var(--service-surface-muted);
  color: var(--service-text-muted);
  font-size: 13px;
  text-overflow: ellipsis;
  white-space: nowrap;
`;
