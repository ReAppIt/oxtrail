import type { Annotation } from "@/lib/annotations";
import { namesSurveyAnswers, rememberQuestionLabels } from "@/lib/property-names";

export type User = { id: string; email: string; name: string; is_admin: boolean };

export type AuthState = { user: User | null; has_users: boolean; sign_up_open: boolean };

/** An error answer from Oxtrail: `code` for the program, `detail` to show people, `attr` the field. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    detail: string,
    readonly attr?: string,
  ) {
    super(detail);
  }
}

async function request<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
): Promise<T> {
  const response = await fetch(path, {
    method,
    signal,
    credentials: "same-origin",
    headers: body === undefined ? undefined : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!response.ok) {
    const problem = (await response.json().catch(() => ({}))) as {
      code?: string;
      detail?: string;
      /** PostHog's `{"success": false, "error"}` answers, such as a deleted flag's actions. */
      error?: string;
      attr?: string | null;
    };
    throw new ApiError(
      response.status,
      problem.code ?? "unknown",
      problem.detail ?? problem.error ?? "Something went wrong. Try again.",
      problem.attr ?? undefined,
    );
  }
  return (response.status === 204 ? undefined : await response.json()) as T;
}

export type Invite = {
  id: string;
  email: string;
  created_at: string;
  expires_at: string;
  url?: string;
};

export type ApiKey = {
  id: string;
  label: string;
  mask_value: string;
  created_at: string;
  last_used_at: string | null;
  value?: string;
};

export type Project = {
  /** The project's number: its id in PostHog's API, the dashboard's links and Sentry DSNs. */
  id: number;
  uuid: string;
  name: string;
  api_token: string;
  created_at: string;
  /** Session replay on: SDKs record when this is true. */
  session_recording_opt_in: boolean;
  /** Recordings keep browser console logs. */
  capture_console_log_opt_in: boolean;
  /** How long new recordings are kept. */
  session_recording_retention_period: RecordingRetention;
  /** `null` keeps logs for the default 14 days. */
  logs_settings: { retention_days?: number } | null;
  /** posthog-js sends `$web_vitals` events. */
  autocapture_web_vitals_opt_in: boolean;
  /** `null`: all four metrics. */
  autocapture_web_vitals_allowed_metrics: ("LCP" | "CLS" | "FCP" | "INP")[] | null;
  /** Remote config lists the running surveys only when this is true. */
  surveys_opt_in: boolean;
};

export type RecordingRetention = "30d" | "90d" | "1y" | "5y";

export type Recording = {
  id: string;
  distinct_id: string;
  viewed: boolean;
  recording_duration: number;
  active_seconds: number;
  start_time: string;
  end_time: string;
  click_count: number;
  keypress_count: number;
  console_error_count: number;
  start_url: string | null;
  snapshot_source: string;
  snapshot_library: string | null;
  ongoing: boolean;
  person: { id: string | null; name: string | null; distinct_ids: string[] };
};

export type RecordingPage = { results: Recording[]; has_next: boolean; next_cursor?: string };

export type ConsoleLog = { timestamp: string; level: "info" | "warn" | "error"; message: string };

export type Page<T> = { results: T[]; next: string | null };

export type EventRow = {
  id: string;
  event: string;
  distinct_id: string;
  timestamp: string;
  properties: Record<string, unknown>;
  person: { id: string; name: string; is_identified: boolean } | null;
};

export type Person = {
  id: string;
  name: string;
  distinct_ids: string[];
  properties: Record<string, unknown>;
  is_identified: boolean;
  created_at: string;
};

/** A kind of group events name in `$groups`, such as "company", at its index 0 to 4. */
export type GroupType = {
  group_type: string;
  group_type_index: number;
  name_singular: string | null;
  name_plural: string | null;
  created_at: string;
};

export type Group = {
  group_type_index: number;
  group_key: string;
  group_properties: Record<string, unknown>;
  created_at: string;
};

/** An event or property name of the project, seen or defined ahead. */
export type Definition = {
  id: string;
  name: string;
  description: string | null;
  property_type?: string | null;
};

/** PostHog's offset-paged lists, such as `event_definitions`. */
export type OffsetPage<T> = { count: number; next: string | null; results: T[] };

/** One row of a `TrendsQuery` answer: a series or a formula, or one breakdown value of it. */
export type TrendsRow = {
  /** A formula's number is null where it isn't finite; its row on a total display has no data. */
  data: (number | null)[] | null;
  labels?: string[];
  days: string[];
  count: number | null;
  label: string;
  order: number;
  custom_name: string | null;
  breakdown_value?: string | string[];
  aggregated_value?: number | null;
  compare_label?: "current" | "previous" | null;
};

export type TrendsResponse = {
  results: TrendsRow[];
  hasMore: boolean;
  resolved_date_range: { date_from: string; date_to: string };
};

/** One funnel step, counted; with a breakdown the steps carry its value. */
export type FunnelStep = {
  name: string | null;
  custom_name: string | null;
  order: number;
  count: number;
  average_conversion_time: number | null;
  median_conversion_time: number | null;
  breakdown_value?: string[];
};

/** One retention cohort: how many of it came back in each later period. */
export type RetentionRow = {
  breakdown_value: string | null;
  date: string;
  label: string;
  values: { count: number; label: string }[];
};

/** One status of a `LifecycleQuery` answer: its actors per period, dormant ones below zero. */
export type LifecycleRow = {
  status: "new" | "returning" | "resurrecting" | "dormant";
  data: number[];
  count: number;
  labels: string[];
  days: string[];
  label: string;
  custom_name: string | null;
};

/** One series of a `StickinessQuery` answer: how many actors were active in 1, 2, … intervals. */
export type StickinessRow = {
  data: number[];
  count: number;
  labels: string[];
  days: number[];
  label: string;
  order: number;
  custom_name: string | null;
  compare_label?: "current" | "previous";
};

/** A query answer; `results` depends on the query's kind. */
export type QueryResponse = { results: unknown };

export type UserBasic = { id: string; first_name: string; email: string } | null;

/** A saved insight, as PostHog's `insights` API returns it. */
export type Insight = {
  id: number;
  short_id: string;
  name: string | null;
  derived_name: string | null;
  description: string | null;
  query: Record<string, unknown>;
  result: unknown;
  dashboards: number[];
  created_by: UserBasic;
  last_modified_at: string;
  query_status: { error: boolean; error_message: string } | null;
};

export type DashboardTile = {
  id: number;
  insight: Insight | null;
  text: { body: string } | null;
  order: number;
};

export type Dashboard = {
  id: number;
  name: string | null;
  description: string;
  pinned: boolean;
  created_at: string;
  filters?: { date_from?: string | null; date_to?: string | null };
  tiles?: DashboardTile[];
};

export type IssueStatus = "active" | "resolved" | "suppressed";

export type ErrorIssue = {
  id: string;
  name: string | null;
  description: string | null;
  status: IssueStatus;
  severity: string | null;
  first_seen: string | null;
  /** A user of the organization, by their id. */
  assignee: { id: string; type: "user" } | null;
  /** How a resolved issue reopens: on any occurrence, or on one from a newer release. */
  resolved_until: "next_occurrence" | "new_release" | null;
};

/** A fingerprint that groups exceptions into the issue. */
export type IssueFingerprint = {
  id: string;
  fingerprint: string;
  issue_id: string;
  created_at: string;
};

export type ErrorIssueRow = ErrorIssue & {
  last_seen: string;
  library: string | null;
  function: string | null;
  source: string | null;
  aggregations: { occurrences: number; users: number; sessions: number };
};

export type ErrorIssueDetail = ErrorIssue & {
  last_seen: string | null;
  impact: { occurrences: number; users: number; sessions: number };
  trend: { direction: string; current_occurrences: number; previous_occurrences: number };
};

export type IssueEvent = {
  uuid: string;
  timestamp: string;
  distinct_id: string;
  properties: Record<string, unknown>;
};

/** A release of the project's app, as PostHog's CLI makes it from git. */
export type Release = {
  id: string;
  hash_id: string;
  created_at: string;
  metadata: Record<string, unknown> | null;
  version: string;
  /** The app's name, such as its repository's. */
  project: string;
};

/** An uploaded source map and the minified script it maps, as PostHog's CLI uploads them. */
export type SymbolSet = {
  id: string;
  ref: string;
  created_at: string;
  last_used: string | null;
  failure_reason: string | null;
  has_uploaded_file: boolean;
  /** Bytes on disk. */
  size: number | null;
  release: Release | null;
};

export type ContextLine = { number: number; line: string };

/** A resolved frame's original source: lines before, its own line, lines after. */
export type FrameContext = { before: ContextLine[]; line: ContextLine; after: ContextLine[] };

/** A frame resolved through a symbol set, with its source context. */
export type StackFrameRecord = {
  raw_id: string;
  resolved: boolean;
  context: FrameContext | null;
  symbol_set_ref: string | null;
};

/** PostHog's `{count, next, previous, results}` pages. */
export type CountedPage<T> = {
  count: number;
  next: string | null;
  previous: string | null;
  results: T[];
};

/** One log line, as PostHog's logs API returns it. */
export type LogRow = {
  uuid: string;
  body: string;
  timestamp: string;
  severity_text: string;
  attributes: Record<string, string>;
  resource_attributes: Record<string, string>;
  instrumentation_scope: string;
  trace_id: string;
  /** Every line observed before it is stored; send it back as `liveLogsCheckpoint` for the lines since. */
  live_logs_checkpoint: string | null;
};

export type LogsPage = { results: LogRow[]; hasMore: boolean; nextCursor: string | null };

export type SurveyType = "popover" | "widget" | "api";

export type QuestionType = "open" | "link" | "rating" | "single_choice" | "multiple_choice";

/** A question as stored; fields the portal doesn't edit, such as `branching`, are kept as they are. */
export type SurveyQuestion = {
  id?: string;
  type: QuestionType;
  question: string;
  description?: string | null;
  optional?: boolean;
  buttonText?: string;
  choices?: string[];
  /** The last choice takes typed text. */
  hasOpenChoice?: boolean;
  display?: "number" | "emoji";
  scale?: number;
  lowerBoundLabel?: string;
  upperBoundLabel?: string;
  link?: string | null;
  isNpsQuestion?: boolean;
  branching?: {
    type: string;
    index?: number;
    responseValues?: Record<string, number | string>;
  } | null;
  [key: string]: unknown;
};

/** PostHog's survey display conditions; the SDKs read them. */
export type SurveyConditions = {
  url?: string;
  urlMatchType?: string;
  deviceTypes?: string[];
  deviceTypesMatchType?: string;
  seenSurveyWaitPeriodInDays?: number | null;
  events?: { values?: { name: string; [key: string]: unknown }[]; repeatedActivation?: boolean };
  [key: string]: unknown;
};

/** A survey as PostHog's `SurveySerializer` answers it, the fields the portal reads. */
export type Survey = {
  id: string;
  name: string;
  description: string;
  type: SurveyType;
  questions: SurveyQuestion[];
  conditions: SurveyConditions | null;
  appearance: Record<string, unknown> | null;
  created_at: string;
  created_by: UserBasic;
  start_date: string | null;
  end_date: string | null;
  archived: boolean;
  responses_limit: number | null;
  enable_partial_responses: boolean | null;
};

export type SurveyEventStats = {
  total_count: number;
  total_count_only_seen: number;
  unique_persons: number;
  unique_persons_only_seen: number;
  first_seen: string | null;
  last_seen: string | null;
};

/** One answerable question's results; `distribution` counts each value or choice. */
export type QuestionStats = {
  question_id: string;
  question_index: number;
  question_text: string;
  question_type: QuestionType;
  response_count: number;
  distribution: Record<string, number>;
  average: number | null;
};

export type SurveyStats = {
  /** Empty while nothing was recorded in the range. */
  stats: Partial<Record<"survey shown" | "survey dismissed" | "survey sent", SurveyEventStats>>;
  /** Percentages, rounded to two decimals. */
  rates: {
    response_rate: number;
    dismissal_rate: number;
    unique_users_response_rate: number;
    unique_users_dismissal_rate: number;
  };
  start_date?: string;
  end_date?: string;
  per_question_stats?: QuestionStats[];
};

export type SurveyResponse = {
  uuid: string;
  distinct_id: string;
  /** The person behind `distinct_id`, null when none is stored. */
  person: { id: string; name: string } | null;
  submitted_at: string;
  outcome: "completed" | "dismissed" | "abandoned";
  answers: {
    question_id: string;
    question_index: number;
    question_text: string;
    question_type: QuestionType;
    answer: string | string[];
  }[];
};

/** A page may hold fewer rows than asked for: the next one starts at the rows taken. */
export type SurveyResponsePage = { results: SurveyResponse[]; has_more: boolean };

export type SurveyQuestionLabel = {
  question_id: string;
  question_index: number;
  question_text: string;
  survey_id: string;
  survey_name: string;
};

/** One filter of a condition set: a person or group property, or another flag by its id. */
export type FlagProperty = {
  key: string;
  type: "person" | "group" | "flag" | "cohort";
  operator?: string | null;
  value?: unknown;
  group_type_index?: number | null;
  [key: string]: unknown;
};

/** A condition set; fields the portal doesn't edit, such as `sort_key`, are kept as they are. */
export type FlagCondition = {
  properties?: FlagProperty[] | null;
  rollout_percentage?: number | null;
  /** Every match gets this variant instead of the split. */
  variant?: string | null;
  aggregation_group_type_index?: number | null;
  description?: string | null;
  [key: string]: unknown;
};

export type FlagVariant = {
  key: string;
  name?: string | null;
  rollout_percentage: number;
  [key: string]: unknown;
};

/** PostHog's v1 `filters`; payloads are JSON text by variant key, or by `"true"`. */
export type FlagFilters = {
  groups?: FlagCondition[];
  multivariate?: { variants: FlagVariant[]; [key: string]: unknown } | null;
  aggregation_group_type_index?: number | null;
  payloads?: Record<string, string>;
  [key: string]: unknown;
};

export type EvaluationRuntime = "all" | "client" | "server";

/** A flag as PostHog's `FeatureFlagSerializer` answers it, the fields the portal reads. */
export type FeatureFlag = {
  id: number;
  key: string;
  /** Its description. */
  name: string;
  filters: FlagFilters;
  active: boolean;
  archived: boolean;
  deleted: boolean;
  /** One more on every change; a change sends the one it started from. */
  version: number;
  created_at: string;
  updated_at: string;
  created_by: UserBasic;
  last_modified_by: UserBasic;
  ensure_experience_continuity: boolean;
  is_remote_configuration: boolean;
  evaluation_runtime: EvaluationRuntime;
  bucketing_identifier: string | null;
  tags: string[];
  last_called_at: string | null;
};

export type FlagListFilters = {
  search?: string;
  active?: "true" | "false";
  archived?: "true";
  deleted?: "true";
  type?: "boolean" | "multivariant" | "remote_config";
  limit?: string;
  offset?: string;
};

/** The `OXTRAIL_GEOIP_DB` file in use. */
export type GeoipDatabase = {
  database_type: string;
  build_epoch: number;
  description: string | null;
};

function query(params: Record<string, string | undefined>) {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value) search.set(key, value);
  }
  const text = search.toString();
  return text ? `?${text}` : "";
}

export const api = {
  authState: () => request<AuthState>("GET", "/api/auth/state"),
  signUp: (body: { name: string; email: string; password: string; invite?: string }) =>
    request<User>("POST", "/api/signup", body),
  checkInvite: (token: string) =>
    request<{ email: string }>("GET", `/api/invites/check${query({ token })}`),
  users: () => request<Page<User>>("GET", "/api/users/"),
  /** Removes a member; their sessions and personal API keys end with them. */
  removeMember: (id: string) =>
    request<void>("DELETE", `/api/organizations/@current/members/${id}/`),
  /** Changes the signed-in user's password; their other sessions end. */
  changePassword: (body: { current_password: string; password: string }) =>
    request<User>("PATCH", "/api/users/@me/", body),
  invites: () => request<Page<Invite>>("GET", "/api/invites/"),
  invite: (email: string) => request<Invite>("POST", "/api/invites/", { email }),
  revokeInvite: (id: string) => request<void>("DELETE", `/api/invites/${id}/`),
  apiKeys: () => request<Page<ApiKey>>("GET", "/api/personal_api_keys/"),
  createApiKey: (label: string) => request<ApiKey>("POST", "/api/personal_api_keys/", { label }),
  deleteApiKey: (id: string) => request<void>("DELETE", `/api/personal_api_keys/${id}/`),
  logIn: (body: { email: string; password: string }) => request<User>("POST", "/api/login", body),
  logOut: () => request<void>("POST", "/api/logout"),
  geoip: () => request<{ database: GeoipDatabase | null }>("GET", "/api/geoip/"),
  projects: () => request<Page<Project>>("GET", "/api/projects/"),
  project: (id: string | number) => request<Project>("GET", `/api/projects/${id}/`),
  createProject: (name: string) => request<Project>("POST", "/api/projects/", { name }),
  /** A new project token; the old one stops working at once. */
  resetToken: (id: number) => request<Project>("PATCH", `/api/projects/${id}/reset_token/`),
  updateProject: (
    id: number,
    changes: Partial<
      Pick<
        Project,
        | "name"
        | "session_recording_opt_in"
        | "capture_console_log_opt_in"
        | "session_recording_retention_period"
        | "logs_settings"
        | "autocapture_web_vitals_opt_in"
        | "autocapture_web_vitals_allowed_metrics"
        | "surveys_opt_in"
      >
    >,
  ) => request<Project>("PATCH", `/api/projects/${id}/`, changes),
  /** Newest first; `status` is `draft`, `running` or `complete`. */
  surveys: (
    project: string,
    filters: { status?: string; archived?: string; search?: string; limit?: string },
  ) => request<CountedPage<Survey>>("GET", `/api/projects/${project}/surveys/${query(filters)}`),
  survey: (project: string, id: string) =>
    request<Survey>("GET", `/api/projects/${project}/surveys/${id}/`),
  createSurvey: (project: string, body: Record<string, unknown>) =>
    request<Survey>("POST", `/api/projects/${project}/surveys/`, body),
  updateSurvey: (project: string, id: string, body: Record<string, unknown>) =>
    request<Survey>("PATCH", `/api/projects/${project}/surveys/${id}/`, body),
  /** Deletes the survey and its stored answers. */
  deleteSurvey: (project: string, id: string) =>
    request<void>("DELETE", `/api/projects/${project}/surveys/${id}/`),
  launchSurvey: (project: string, id: string) =>
    request<Survey>("POST", `/api/projects/${project}/surveys/${id}/launch/`),
  stopSurvey: (project: string, id: string) =>
    request<Survey>("POST", `/api/projects/${project}/surveys/${id}/stop/`),
  /** Submissions with a response since the project's first launch, by survey id; surveys without one are left out. */
  surveyResponseCounts: (project: string, ids: string[]) =>
    request<Record<string, number>>(
      "GET",
      `/api/projects/${project}/surveys/responses_count/${query({ survey_ids: ids.join(",") })}`,
    ),
  /** Per-question stats count archived responses even with `exclude_archived`. */
  surveyStats: (
    project: string,
    id: string,
    filters: { date_from?: string; exclude_archived?: string },
  ) =>
    request<SurveyStats>(
      "GET",
      `/api/projects/${project}/surveys/${id}/stats/${query({ include_per_question_stats: "true", ...filters })}`,
    ),
  /** One row per submission, newest first; with `question_id`, those that answered it. */
  surveyResponses: (
    project: string,
    id: string,
    filters: {
      question_id?: string;
      since?: string;
      exclude_archived?: string;
      limit: string;
      offset: string;
    },
  ) =>
    request<SurveyResponsePage>(
      "GET",
      `/api/projects/${project}/surveys/${id}/responses/${query(filters)}`,
    ),
  archivedSurveyResponses: (project: string, id: string) =>
    request<string[]>("GET", `/api/projects/${project}/surveys/${id}/archived-response-uuids/`),
  /** Archives a response, or brings it back with `archived` false. */
  archiveSurveyResponse: (project: string, id: string, uuid: string, archived: boolean) =>
    request<unknown>(
      "POST",
      `/api/projects/${project}/surveys/${id}/responses/${uuid}/${archived ? "archive" : "unarchive"}/`,
    ),
  /** Each survey question with an id, its text cut at 200 bytes. */
  surveyQuestionLabels: (project: string) =>
    request<{ labels: SurveyQuestionLabel[] }>(
      "GET",
      `/api/projects/${project}/surveys/question_labels/`,
    ),
  /** Newest first; survey flags never show, archived ones only with `archived`. */
  featureFlags: (project: string, filters: FlagListFilters) =>
    request<CountedPage<FeatureFlag>>(
      "GET",
      `/api/projects/${project}/feature_flags/${query(filters)}`,
    ),
  /** The flag, deleted ones too. */
  featureFlag: (project: string, id: string | number) =>
    request<FeatureFlag>("GET", `/api/projects/${project}/feature_flags/${id}/`),
  createFeatureFlag: (project: string, body: Record<string, unknown>) =>
    request<FeatureFlag>("POST", `/api/projects/${project}/feature_flags/`, body),
  /** With `version` and `original_flag`, a field someone else changed meanwhile answers 409. */
  updateFeatureFlag: (project: string, id: number, body: Record<string, unknown>) =>
    request<FeatureFlag>("PATCH", `/api/projects/${project}/feature_flags/${id}/`, body),
  /** `enable` and `disable` answer 409 when `version` isn't the stored one. */
  flagAction: (
    project: string,
    id: number,
    action: "enable" | "disable" | "archive" | "unarchive",
    version: number,
  ) =>
    request<FeatureFlag>("POST", `/api/projects/${project}/feature_flags/${id}/${action}/`, {
      version,
    }),
  setConditionRollout: (
    project: string,
    id: number,
    body: { condition_index: number; rollout_percentage: number | string; version: number },
  ) =>
    request<FeatureFlag>(
      "POST",
      `/api/projects/${project}/feature_flags/${id}/set_release_condition_rollout/`,
      body,
    ),
  /** `variant_key` names the variant everyone gets; a boolean flag sends none. */
  rollOutToEveryone: (
    project: string,
    id: number,
    body: { version: number; variant_key?: string },
  ) =>
    request<FeatureFlag>(
      "POST",
      `/api/projects/${project}/feature_flags/${id}/roll_out_to_everyone/`,
      body,
    ),
  /** The active flags whose conditions read this one. */
  dependentFlags: (project: string, id: number) =>
    request<{ id: number; key: string; name: string }[]>(
      "GET",
      `/api/projects/${project}/feature_flags/${id}/dependent_flags/`,
    ),
  /** `events` and `console_log_filters` are JSON lists, as PostHog's list takes them. */
  recordings: (
    project: string,
    filters: {
      date_from?: string;
      limit?: string;
      after?: string;
      events?: string;
      console_log_filters?: string;
      operand?: "AND" | "OR";
    },
  ) =>
    request<RecordingPage>("GET", `/api/projects/${project}/session_recordings/${query(filters)}`),
  recording: (project: string, id: string) =>
    request<Recording>("GET", `/api/projects/${project}/session_recordings/${id}/`),
  markViewed: (project: string, id: string) =>
    request<{ success: boolean }>("PATCH", `/api/projects/${project}/session_recordings/${id}/`, {
      viewed: true,
    }),
  snapshotSources: (project: string, id: string) =>
    request<{ sources: { blob_key: string }[] }>(
      "GET",
      `/api/projects/${project}/session_recordings/${id}/snapshots/`,
    ),
  /** Blocks `start..=end` as JSON lines of `[windowId, event]`. */
  snapshotBlocks: async (project: string, id: string, start: number, end: number) => {
    const response = await fetch(
      `/api/projects/${project}/session_recordings/${id}/snapshots/${query({ source: "blob_v2", start_blob_key: String(start), end_blob_key: String(end) })}`,
      { credentials: "same-origin" },
    );
    if (!response.ok)
      throw new ApiError(response.status, "unknown", "The recording can't be loaded.");
    return response.text();
  },
  consoleLogs: (project: string, id: string) =>
    request<{ results: ConsoleLog[] }>(
      "GET",
      `/api/projects/${project}/session_recordings/${id}/console_logs/?limit=500`,
    ),
  /** `properties` is a JSON list of PostHog's property filters; `after` an ISO time. */
  events: (
    project: string,
    filters: { event?: string; person_id?: string; properties?: string; after?: string },
  ) => request<Page<EventRow>>("GET", `/api/projects/${project}/events/${query(filters)}`),
  persons: (project: string, filters: { search?: string }) =>
    request<Page<Person>>("GET", `/api/projects/${project}/persons/${query(filters)}`),
  person: (project: string, id: string) =>
    request<Person>("GET", `/api/projects/${project}/persons/${id}/`),
  groupTypes: (project: string) =>
    request<GroupType[]>("GET", `/api/projects/${project}/groups_types/`),
  groups: (project: string, filters: { group_type_index: number; search?: string }) =>
    request<Page<Group>>(
      "GET",
      `/api/projects/${project}/groups/${query({ group_type_index: String(filters.group_type_index), search: filters.search })}`,
    ),
  group: (project: string, index: number, key: string) =>
    request<Group>(
      "GET",
      `/api/projects/${project}/groups/find/${query({ group_type_index: String(index), group_key: key })}`,
    ),
  eventDefinitions: (project: string) =>
    request<OffsetPage<Definition>>(
      "GET",
      `/api/projects/${project}/event_definitions/${query({ limit: "500", exclude_hidden: "true" })}`,
    ),
  /** A `group` type names its group type by `groupTypeIndex`; survey answers' names are loaded for `propertyName`. */
  propertyDefinitions: async (
    project: string,
    type: "event" | "person" | "group",
    groupTypeIndex?: number,
  ) => {
    const page = await request<OffsetPage<Definition>>(
      "GET",
      `/api/projects/${project}/property_definitions/${query({ type, group_type_index: groupTypeIndex?.toString(), limit: "500", exclude_hidden: "true" })}`,
    );
    if (namesSurveyAnswers(page.results.map((definition) => definition.name))) {
      await api.surveyQuestionLabels(project).then(
        (answer) => rememberQuestionLabels(project, answer.labels),
        () => undefined,
      );
    }
    return page;
  },
  /** Runs one of PostHog's typed queries, such as a `TrendsQuery`. */
  query: <T>(project: string, body: Record<string, unknown>) =>
    request<T>("POST", `/api/projects/${project}/query/`, { query: body }),
  insights: (project: string) =>
    request<OffsetPage<Insight>>(
      "GET",
      `/api/projects/${project}/insights/${query({ limit: "1000" })}`,
    ),
  /** A saved insight by id or short id, with its results computed now. */
  insight: (project: string, id: string) =>
    request<Insight>(
      "GET",
      `/api/projects/${project}/insights/${id}/${query({ refresh: "blocking" })}`,
    ),
  createInsight: (project: string, body: Record<string, unknown>) =>
    request<Insight>("POST", `/api/projects/${project}/insights/`, body),
  updateInsight: (project: string, id: number, body: Record<string, unknown>) =>
    request<Insight>("PATCH", `/api/projects/${project}/insights/${id}/`, body),
  dashboards: (project: string) =>
    request<OffsetPage<Dashboard>>(
      "GET",
      `/api/projects/${project}/dashboards/${query({ limit: "1000" })}`,
    ),
  /** A dashboard with its tiles' results computed now. */
  dashboard: (project: string, id: string) =>
    request<Dashboard>(
      "GET",
      `/api/projects/${project}/dashboards/${id}/${query({ refresh: "blocking" })}`,
    ),
  createDashboard: (project: string, body: Record<string, unknown>) =>
    request<Dashboard>("POST", `/api/projects/${project}/dashboards/`, body),
  updateDashboard: (project: string, id: number, body: Record<string, unknown>) =>
    request<Dashboard>("PATCH", `/api/projects/${project}/dashboards/${id}/`, body),
  issues: (project: string, body: Record<string, unknown>) =>
    request<{ results: ErrorIssueRow[]; hasMore: boolean }>(
      "POST",
      `/api/projects/${project}/error_tracking/query/issues/`,
      body,
    ),
  issue: (project: string, issueId: string, dateFrom: string) =>
    request<ErrorIssueDetail>("POST", `/api/projects/${project}/error_tracking/query/issue/`, {
      issueId,
      dateRange: { date_from: dateFrom },
    }),
  issueEvents: (project: string, issueId: string, dateFrom: string) =>
    request<{ results: IssueEvent[] }>(
      "POST",
      `/api/projects/${project}/error_tracking/query/issue_events/`,
      { issueId, dateRange: { date_from: dateFrom }, limit: 1 },
    ),
  updateIssue: (project: string, id: string, body: Record<string, unknown>) =>
    request<ErrorIssue>("PATCH", `/api/projects/${project}/error_tracking/issues/${id}/`, body),
  /** Assigns the issue to a user of the organization, or unassigns it with `null`. */
  assignIssue: (project: string, id: string, user: string | null) =>
    request<{ success: boolean }>(
      "PATCH",
      `/api/projects/${project}/error_tracking/issues/${id}/assign/`,
      { assignee: user ? { type: "user", id: user } : null },
    ),
  /** Moves the fingerprints of `ids` to `target` and deletes those issues. */
  mergeIssues: (project: string, target: string, ids: string[]) =>
    request<{ success: boolean }>(
      "POST",
      `/api/projects/${project}/error_tracking/issues/${target}/merge/`,
      { ids },
    ),
  /** Moves each fingerprint to a new issue of its own. */
  splitIssue: (project: string, id: string, fingerprints: string[]) =>
    request<{ success: boolean; new_issue_ids: string[] }>(
      "POST",
      `/api/projects/${project}/error_tracking/issues/${id}/split/`,
      { fingerprints: fingerprints.map((fingerprint) => ({ fingerprint })) },
    ),
  /** The issue's fingerprints, first seen first. */
  issueFingerprints: (project: string, issueId: string) =>
    request<CountedPage<IssueFingerprint>>(
      "GET",
      `/api/projects/${project}/error_tracking/fingerprints/${query({ issue_id: issueId, limit: "100" })}`,
    ),
  symbolSets: (project: string) =>
    request<CountedPage<SymbolSet>>(
      "GET",
      `/api/projects/${project}/error_tracking/symbol_sets/${query({ limit: "100" })}`,
    ),
  deleteSymbolSet: (project: string, id: string) =>
    request<void>("DELETE", `/api/projects/${project}/error_tracking/symbol_sets/${id}/`),
  /** Newest first. */
  releases: (project: string) =>
    request<CountedPage<Release>>(
      "GET",
      `/api/projects/${project}/error_tracking/releases/${query({ limit: "100" })}`,
    ),
  /** Deletes the release and its symbol sets. */
  deleteRelease: (project: string, id: string) =>
    request<void>("DELETE", `/api/projects/${project}/error_tracking/releases/${id}/`),
  /** The records of resolved frames, by their `raw_id`, with their source context. */
  stackFrames: (project: string, rawIds: string[]) =>
    request<{ results: StackFrameRecord[] }>(
      "POST",
      `/api/projects/${project}/error_tracking/stack_frames/batch_get/`,
      { raw_ids: rawIds },
    ),
  /** This project's annotations and its organization's, undated first, then newest first. */
  annotations: (project: string, filters: Record<string, string | undefined>) =>
    request<CountedPage<Annotation>>(
      "GET",
      `/api/projects/${project}/annotations/${query(filters)}`,
    ),
  createAnnotation: (project: string, body: Record<string, unknown>) =>
    request<Annotation>("POST", `/api/projects/${project}/annotations/`, body),
  /** Changes the fields `body` has; `{deleted: true}` deletes it. */
  updateAnnotation: (project: string, id: number, body: Record<string, unknown>) =>
    request<Annotation>("PATCH", `/api/projects/${project}/annotations/${id}/`, body),
  /** The page after this one: `next` from a counted page. */
  nextCounted: <T>(next: string) => request<CountedPage<T>>("GET", next),
  logs: (project: string, body: Record<string, unknown>, signal?: AbortSignal) =>
    request<LogsPage>("POST", `/api/projects/${project}/logs/query/`, { query: body }, signal),
  /** The services that sent logs since the range began, most recently seen first. */
  logServices: (project: string) =>
    request<{ results: { name: string; count: number }[] }>(
      "GET",
      `/api/projects/${project}/logs/values/${query({
        key: "service.name",
        attribute_type: "resource",
        dateRange: JSON.stringify({ date_from: "-7d" }),
      })}`,
    ),
  /** The page after this one: `next` from a list answer. */
  next: <T>(next: string) => request<Page<T>>("GET", next),
};
