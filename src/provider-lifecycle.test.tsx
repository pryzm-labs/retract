import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { StrictMode } from "react";
import App from "./App";
import { api } from "./api.desktop";
import { messageKey } from "./components/ResultsList";
import fixture from "./test/fixtures/provider-lifecycle.json";
import type { MessageSnapshot } from "./types";
import { decodeContext, decodeScope, decodeContent, decodeRef } from "./providers/contract";
import { resourceId } from "./providers/identity";
import { contentView } from "./providers/telegram";
import { wireMessage, wireJob, wireSnapshot, wirePlan, wireChat, deletionDescriptor, lifecycleContext, lifecycleMessages, lifecycleChats } from "./test/lifecycle-wire";

// Exercise App -> real desktop adapter. Only the native IPC transport is fake.
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@retract/api", async () => import("./api.desktop"));

type FixtureMessage = typeof fixture.messages[number];
type FixtureContext = typeof fixture.context;

const xContext = { ...fixture.context, scope: { ...fixture.context.scope, provider: "x" } };
const archiveInventory = {
  active: false, progress: null, importScope: null, retryAvailable: false, failureCode: null, warningDetails: [],
  sources: [{ scope: xContext.scope, accountLabel: "Saved X archive", warningCount: 0 }]
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((finish, fail) => { resolve = finish; reject = fail; });
  return { promise, resolve, reject };
}

function installTransport(options: {
  messages?: FixtureMessage[];
  context?: FixtureContext;
  jobs?: unknown[];
  poll?: () => Promise<unknown[]>;
  refresh?: () => Promise<unknown[]>;
  search?: (query: string) => Promise<FixtureMessage[]>;
  switchContext?: FixtureContext;
  switchMessages?: FixtureMessage[];
  intents?: (targets: unknown[]) => Promise<unknown[]>;
  execute?: () => Promise<unknown>;
} = {}) {
  let currentContext = options.context ?? fixture.context;
  let messages = options.messages ?? fixture.messages.slice(0, 2);
  const transport = vi.mocked(invoke);
  transport.mockImplementation(async (command, args) => {
    const captured = structuredClone(currentContext);
    const request = (args as { request: { payload: Record<string, unknown> } }).request;
    const envelope = (payload: unknown) => ({ contractVersion: 2, context: captured, payload });
    switch (command) {
      case "get_bootstrap_snapshot_v2":
      case "get_snapshot_v2": {
        const next = wireSnapshot(captured, options.jobs);
        if (captured.scope.provider === "x") return { ...next, payload: { ...next.payload, auth: { schema: "x.account", version: 1, payload: { accountLabel: "Archive owner" } } } };
        next.payload.chats = next.payload.chats.map(chat => ({ ...chat, scope: captured.scope }));
        return next;
      }
      case "get_connection_settings_v2": return envelope(fixture.connectionSettings);
      case "get_discord_import_v2": return envelope(archiveInventory);
      case "search_messages_v2": {
        if (captured.scope.provider === "x") {
          const scope = decodeScope(captured.scope);
          const resource = { provider: scope.provider, accountId: scope.accountId, resourceKind: "content" as const,
            locatorSchema: "x.post", locatorVersion: 1, canonicalKey: "9007199254740995", locatorPayload: { id: "9007199254740995" } };
          const post = { ...wireMessage(fixture.messages[0]), scope, resource, id: resourceId(resource), kind: "text", evidence: "archive", providerMetadata: null, searchableText: "Synthetic authored post" };
          return envelope({ items: [post], nextCursor: null, completion: "complete" });
        }
        const filters = request.payload.filters as { payload: { contentKinds: string[] } };
        const visible = filters.payload.contentKinds.length ? [] : options.search && request.payload.query === "late" ? await options.search("late") : messages;
        return envelope({ items: visible.map(wireMessage), nextCursor: null, completion: "complete" });
      }
      case "prepare_selection_v2": return envelope(wirePlan(captured, request.payload.messageRefs as unknown[]));
      case "prepare_intent_v2": {
        const plan = wirePlan(captured, request.payload.targets as unknown[]);
        if (request.payload.actionId === "remove_chat_for_self") {
          plan.steps = plan.steps.map(step => ({ ...step, descriptor: { ...step.descriptor, kind: "remove_for_current_account", effect: "removed_for_current_account_only" } }));
        }
        return envelope(plan);
      }
      case "get_intents_v2": return envelope(options.intents ? await options.intents(request.payload.targets as unknown[]) : []);
      case "authorize_plan_v2": return envelope({});
      case "start_execution_v2": return envelope(options.execute ? await options.execute() : null);
      case "get_jobs_v2": return envelope((options.poll ? await options.poll() : []).map(j => wireJob(j as typeof fixture.job)));
      case "refresh_chats_v2": return envelope(options.refresh ? await options.refresh() : []);
      case "save_connection_settings_v2":
      case "open_configured_telegram_v2":
        currentContext = options.switchContext ?? fixture.syntheticContext;
        messages = options.switchMessages ?? [fixture.messages[2]];
        return { ...wireSnapshot(currentContext), payload: { ...wireSnapshot(currentContext).payload, chats: wireSnapshot(currentContext).payload.chats.map(chat => ({ ...chat, scope: currentContext.scope })) } };
      default: throw new Error(`Unexpected native boundary command: ${command}`);
    }
  });
  return transport;
}

async function switchToSyntheticAccount() {
  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  fireEvent.click(await screen.findByRole("button", { name: "Save settings" }));
  await screen.findByText("Connection settings applied.");
  fireEvent.click(await screen.findByText("Current synthetic target"));
  expect(screen.getByText("Current synthetic target").closest("article")).toHaveClass("is-selected");
}

describe("provider foundation lifecycle migration gate", () => {
  beforeEach(() => { vi.mocked(invoke).mockReset(); });
  afterEach(() => { vi.useRealTimers(); });

  it("rejects an unregistered provider before displaying Telegram controls", async () => {
    const context = { ...fixture.context, scope: { ...fixture.context.scope, provider: "unknown_archive" } };
    installTransport({ context });
    await expect(api.bootstrapSnapshot()).rejects.toThrow();
  });

  it("continues reconciling jobs after an archive switch is rejected", async () => {
    let rejected = false;
    const transport = installTransport({ jobs: [fixture.job], poll: async () => rejected ? [{ ...fixture.job, status: "completed" }] : [fixture.job] });
    const base = transport.getMockImplementation()!;
    transport.mockImplementation((command, args) => {
      if (command === "select_archive_v2") {
        rejected = true;
        return Promise.reject(new Error("Busy"));
      }
      return base(command, args);
    });
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Switch data source" }));
    fireEvent.click(await screen.findByRole("button", { name: /Saved X archive/ }));
    await waitFor(() => expect(transport.mock.calls.some(([command]) => command === "refresh_chats_v2")).toBe(true), { timeout: 3000 });
  });

  it("opens X archives as searchable read-only sources", async () => {
    installTransport({ context: xContext });
    render(<App />);
    expect(await screen.findByRole("searchbox", { name: "Search archived posts" })).toBeVisible();
    expect(await screen.findByText("Synthetic authored post")).toBeVisible();
    expect(screen.queryByText(/delete for everyone/i)).toBeNull();
    expect(screen.queryByRole("button", { name: /connection settings/i })).toBeNull();
  });

  it("opens data sources from X without waiting for a workspace rediscovery", async () => {
    const transport = installTransport({ context: xContext });
    render(<App />);
    await screen.findByRole("searchbox", { name: "Search archived posts" });
    const base = transport.getMockImplementation()!;
    const rediscovery = deferred<unknown>();
    transport.mockImplementation((command, args) =>
      command === "get_bootstrap_snapshot_v2" ? rediscovery.promise : base(command, args));
    fireEvent.click(screen.getByRole("button", { name: "Back to data sources" }));
    expect(await screen.findByRole("heading", { name: "Choose data source" })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Close source setup" }));
    expect(screen.getByRole("searchbox", { name: "Search archived posts" })).toBeVisible();
  });

  it("returns from X to the configured Telegram workspace without changing settings or sending an archive query", async () => {
    const transport = installTransport({ context: xContext, switchContext: fixture.context, switchMessages: [fixture.messages[0]] });
    render(<App />);
    const archiveQuery = await screen.findByRole("searchbox", { name: "Search archived posts" });
    const sentinel = "archive-only-synthetic-term";
    fireEvent.change(archiveQuery, { target: { value: sentinel } });
    fireEvent.click(screen.getByRole("checkbox", { name: "Privacy findings only" }));
    await waitFor(() => expect(transport).toHaveBeenCalledWith("search_messages_v2", {
      request: expect.objectContaining({ context: xContext, payload: expect.objectContaining({ query: sentinel }) })
    }));
    fireEvent.click(screen.getByRole("button", { name: "Back to data sources" }));
    fireEvent.click(await screen.findByRole("button", { name: /Telegram/ }));
    expect(await screen.findByText("First lossless target")).toBeVisible();
    expect(transport).toHaveBeenCalledWith("open_configured_telegram_v2", {
      request: { contractVersion: 2, context: xContext, payload: {} }
    });
    expect(transport.mock.calls.map(([command]) => command)).not.toContain("save_connection_settings_v2");
    const searches = transport.mock.calls.filter(([command, args]) =>
      command === "search_messages_v2" && (args as { request: { context: FixtureContext } }).request.context.scope.provider === "telegram");
    expect(searches.length).toBeGreaterThan(0);
    for (const [, args] of searches) {
      expect(args).toMatchObject({ request: { payload: { query: "", filters: { payload: { privacyScan: false } } } } });
    }
  });

  it("leaves X searchable and exposes the source picker again when Telegram cannot open", async () => {
    const transport = installTransport({ context: xContext });
    const base = transport.getMockImplementation()!;
    transport.mockImplementation((command, args) =>
      command === "open_configured_telegram_v2" ? Promise.reject(new Error("Telegram unavailable")) : base(command, args));
    render(<App />);
    await screen.findByText("Synthetic authored post");
    fireEvent.click(screen.getByRole("button", { name: "Back to data sources" }));
    fireEvent.click(await screen.findByRole("button", { name: /Telegram/ }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Telegram unavailable");
    expect(screen.getByText("Synthetic authored post")).toBeVisible();
    expect(screen.getByRole("button", { name: "Back to data sources" })).toBeEnabled();
  });

  it.each([true, false])("reopens an archive without signing in to Telegram (settings configured: %s)", async configured => {
    const transport = installTransport({ context: xContext });
    const archiveTransport = transport.getMockImplementation()!;
    let archiveSelected = false;
    transport.mockImplementation(async (command, args) => {
      if (archiveSelected) return archiveTransport(command, args);
      const envelope = (payload: unknown) => ({ contractVersion: 2, context: null, payload });
      if (command === "get_bootstrap_snapshot_v2") return envelope({
        identity: { state: "unavailable" },
        auth: configured ? { schema: "telegram.auth", version: 1, payload: { stage: "waiting_for_phone", hint: null, qrLink: null } } : null,
        catalog: { phase: "idle", total: 0, processed: 0 }, chats: [], recentJobs: [], legacyHistory: []
      });
      if (command === "get_connection_settings_v2") return envelope(configured ? fixture.connectionSettings :
        { ...fixture.connectionSettings, apiId: null, apiHashConfigured: false, setupComplete: false });
      if (command === "get_discord_import_v2") return envelope(archiveInventory);
      if (command === "select_archive_v2") {
        expect(args).toMatchObject({ request: { context: null, payload: { scope: xContext.scope } } });
        archiveSelected = true;
        return archiveTransport("get_snapshot_v2", args);
      }
      throw new Error(`Unexpected signed-out command: ${command}`);
    });
    render(<App />);
    if (configured) {
      expect(await screen.findByRole("heading", { name: "Connect your account" })).toBeVisible();
    } else {
      fireEvent.click(await screen.findByRole("button", { name: /Telegram/ }));
      expect(await screen.findByRole("heading", { name: "Connect Telegram" })).toBeVisible();
    }
    const controls = configured ? screen : within(screen.getByRole("dialog"));
    fireEvent.click(controls.getByRole("button", { name: "Choose data source" }));
    fireEvent.click(await screen.findByRole("button", { name: /Saved X archive/ }));
    expect(await screen.findByText("Synthetic authored post")).toBeVisible();
    expect(transport.mock.calls.map(([command]) => command)).not.toContain("submit_auth_v2");
    expect(transport.mock.calls.map(([command]) => command)).not.toContain("save_connection_settings_v2");
  });

  it("keeps identical native targets in different accounts distinct", () => {
    const first = lifecycleMessages[0];
    const otherAccount = { ...first, scope: decodeScope(fixture.otherScope) };
    expect(messageKey(first))
      .not.toBe(messageKey(otherAccount));
  });

  it.each([
    ["provider", { ...fixture.context.scope, provider: "synthetic" }],
    ["source", { ...fixture.context.scope, sourceId: "22222222-2222-4222-8222-222222222222" }]
  ])("includes %s in selection identity", (_field, scope) => {
    const first = lifecycleMessages[0];
    expect(messageKey(first))
      .not.toBe(messageKey({ ...first, scope: decodeScope(scope) }));
  });

  it("keeps complete same-native records from different providers distinct", () => {
    expect(messageKey(lifecycleMessages[0]))
      .not.toBe(messageKey(contentView(decodeContent(wireMessage(fixture.sameNativeOtherProviderMessage), decodeScope(fixture.sameNativeOtherProviderMessage.scope)))));
  });

  it("preserves both large string targets through actual selection and preparation", async () => {
    const transport = installTransport();
    render(<App />);
    fireEvent.click(await screen.findByText("First lossless target"));
    expect(screen.getByText("Second lossless target").closest("article")).toHaveClass("is-selected");
    fireEvent.click(screen.getByRole("button", { name: /Review deletion/ }));
    await screen.findByText("Delete 2 messages for everyone?");
    const dispatch = transport.mock.calls.find(([command]) => command.startsWith("prepare_selection"));
    expect(dispatch, "selection must reach the real desktop transport").toBeDefined();
    const request = (dispatch![1] as Record<string, unknown>)?.request as {
      messageRefs?: Array<{ messageId: unknown }>;
      payload?: { messageRefs: Array<{ resource: { locatorPayload: { messageId: unknown } } }> };
    };
    // Inspect the actual transport in either migration phase, never reconstruct IDs.
    const targetIds = request.payload
      ? request.payload.messageRefs.map((ref) => ref.resource.locatorPayload.messageId)
      : request.messageRefs?.map((ref) => ref.messageId);
    expect(targetIds).toEqual(["9007199254740992", "9007199254740993"]);
    expect(dispatch).toEqual(["prepare_selection_v2", { request: {
      contractVersion: 2,
      context: fixture.context,
      payload: { messageRefs: [fixture.messages[0].ref, fixture.messages[1].ref] }
    } }]);
  });

  it("publishes a successful settings save after StrictMode replays effect setup", async () => {
    const transport = installTransport();
    render(<StrictMode><App /></StrictMode>);
    await screen.findByText("First lossless target");
    await switchToSyntheticAccount();
    expect(transport.mock.calls.find(([c]) => c === "save_connection_settings_v2")?.[1]).toMatchObject({ request: { context: fixture.context } });
    expect(screen.queryByText("First lossless target")).not.toBeInTheDocument();
  });

  it("keeps a nonnumeric synthetic target scoped through desktop IPC", async () => {
    const transport = installTransport({ context: fixture.syntheticContext, messages: [fixture.messages[2]] });
    render(<App />);
    fireEvent.click(await screen.findByText("Current synthetic target"));
    fireEvent.click(screen.getByRole("button", { name: /Review deletion/ }));
    await waitFor(() => expect(transport.mock.calls.some(([command]) => command.startsWith("prepare_selection"))).toBe(true));
    const dispatch = transport.mock.calls.find(([command]) => command.startsWith("prepare_selection"));
    expect(dispatch).toEqual(["prepare_selection_v2", { request: {
      contractVersion: 2,
      context: fixture.syntheticContext,
      payload: { messageRefs: [fixture.messages[2].ref] }
    } }]);
    expect(JSON.stringify(dispatch)).toContain("message:part/0007");
  });

  it("dispatches targeted refresh with context and scoped conversation refs", async () => {
    const transport = installTransport();
    await api.refreshChats([decodeRef(fixture.dirtyRefs[0])], lifecycleContext);
    expect(transport).toHaveBeenLastCalledWith("refresh_chats_v2", { request: {
      contractVersion: 2,
      context: fixture.context,
      payload: { conversations: [fixture.dirtyRefs[0]] }
    } });
  });

  it("does not expand an album into another conversation with the same grouping ID", async () => {
    installTransport({ messages: [fixture.messages[0], fixture.messages[1], fixture.messages[3]] });
    render(<App />);
    fireEvent.click(await screen.findByText("First lossless target"));
    expect(screen.getByText("Second lossless target").closest("article")).toHaveClass("is-selected");
    expect(screen.getByText("Other conversation album target").closest("article")).not.toHaveClass("is-selected");
  });

  it("retains hidden opaque selections when the media filter hides them", async () => {
    installTransport({ context: fixture.syntheticContext, messages: [fixture.messages[2]] });
    render(<App />);
    fireEvent.click(await screen.findByText("Current synthetic target"));
    fireEvent.click(screen.getByRole("button", { name: "Media" }));
    expect(await screen.findByText("1 selection outside this result view")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Review deletion/ })).toBeEnabled();
  });

  it("preserves the current selection when an old-context targeted refresh resolves", async () => {
    const refresh = deferred<unknown[]>();
    const transport = installTransport({
      jobs: [fixture.job],
      poll: async () => [{ ...fixture.job, status: "completed" }],
      refresh: () => refresh.promise
    });
    render(<App />);
    await screen.findByText("First lossless target");
    await waitFor(() => expect(transport.mock.calls.some(([command]) => command === "refresh_chats_v2")).toBe(true), { timeout: 2000 });
    await switchToSyntheticAccount();
    await act(async () => { refresh.resolve([]); });
    expect(screen.getByText("Current synthetic target").closest("article")).toHaveClass("is-selected");
    expect(within(screen.getByRole("complementary", { name: "Chat navigation" }))
      .getByRole("button", { name: /Synthetic nonnumeric conversation/ })).toBeInTheDocument();
  });

  it("ignores old-context job impacts instead of clearing the current account selection", async () => {
    const poll = deferred<unknown[]>();
    const transport = installTransport({ jobs: [fixture.job], poll: () => poll.promise });
    render(<App />);
    await screen.findByText("First lossless target");
    await waitFor(() => expect(transport.mock.calls.some(([command]) => command === "get_jobs_v2")).toBe(true), { timeout: 2000 });
    await switchToSyntheticAccount();
    await act(async () => { poll.resolve([{ ...fixture.job, status: "completed" }]); });
    expect(screen.getByText("Current synthetic target").closest("article"),
      "a completed old-account job must not reconcile the new account's matching native chat ID")
      .toHaveClass("is-selected");
    expect(transport.mock.calls.filter(([command]) => command.startsWith("refresh_chats"))).toEqual([]);
  });
});

describe("per-conversation cleanup reconciliation", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  });
  afterEach(() => { vi.useRealTimers(); });

  const first = fixture.chats[0], second = fixture.chats[1];
  const firstJob = { ...fixture.job, id: "11111111-1111-4111-8111-111111111111", total: 2, dirtyRefs: [first.ref] };
  const secondJob = { ...fixture.job, id: "22222222-2222-4222-8222-222222222222", total: 2, dirtyRefs: [second.ref] };
  const completed = (job: typeof fixture.job) => ({ ...job, status: "completed", deleted: job.total });
  const navigation = () => within(screen.getByRole("complementary", { name: "Chat navigation" }));

  async function twoPendingRefreshes(overlap: boolean) {
    const older = deferred<unknown[]>(), newer = deferred<unknown[]>();
    const a = { ...firstJob, dirtyRefs: overlap ? [first.ref, second.ref] : [first.ref] };
    let currentJobs = [a, secondJob], refreshCount = 0;
    const transport = installTransport({ jobs: currentJobs, poll: async () => currentJobs, refresh: () => ++refreshCount === 1 ? older.promise : newer.promise });
    render(<App />);
    await screen.findByText("First lossless target");
    currentJobs = [completed(a), secondJob];
    await act(async () => { await vi.advanceTimersByTimeAsync(700); });
    expect(transport.mock.calls.filter(([c]) => c === "refresh_chats_v2")).toHaveLength(1);
    currentJobs = [completed(a), completed(secondJob)];
    await act(async () => { await vi.advanceTimersByTimeAsync(700); });
    expect(transport.mock.calls.filter(([c]) => c === "refresh_chats_v2")).toHaveLength(2);
    return { older, newer, transport };
  }

  it("applies both disjoint completed-job refreshes without resetting catalog or job counters", async () => {
    const { older, newer, transport } = await twoPendingRefreshes(false);
    await act(async () => newer.resolve([]));
    expect(navigation().queryByRole("button", { name: new RegExp(second.title) })).not.toBeInTheDocument();
    expect(screen.getByText("Syncing cleanup…")).toBeInTheDocument();
    await act(async () => older.resolve([]));
    expect(navigation().queryByRole("button", { name: new RegExp(first.title) })).not.toBeInTheDocument();
    expect(screen.queryByText("Syncing cleanup…")).not.toBeInTheDocument();
    expect(transport.mock.calls.filter(([c]) => c === "get_snapshot_v2")).toHaveLength(1);
    for (const id of [firstJob.id, secondJob.id]) expect(within(screen.getByRole("group", { name: `Cleanup job ${id}` })).getByText("completed · 2 deleted")).toBeInTheDocument();
  });

  it.each(["older first", "newer first"])("keeps latest overlapping data and accepts the older disjoint subset: %s", async order => {
    const { older, newer, transport } = await twoPendingRefreshes(true);
    const oldRecords = [{ ...wireChat(first), title: "Accepted disjoint chat" }, { ...wireChat(second), title: "Stale overlapping chat" }];
    const newRecords = [{ ...wireChat(second), title: "Latest overlapping chat" }];
    if (order === "older first") {
      await act(async () => older.resolve(oldRecords));
      expect(navigation().queryByRole("button", { name: /Stale overlapping chat/ })).not.toBeInTheDocument();
      await act(async () => newer.resolve(newRecords));
    } else {
      await act(async () => newer.resolve(newRecords));
      await act(async () => older.resolve(oldRecords));
    }
    expect(navigation().getByRole("button", { name: /Accepted disjoint chat/ })).toBeInTheDocument();
    expect(navigation().getByRole("button", { name: /Latest overlapping chat/ })).toBeInTheDocument();
    expect(navigation().queryByRole("button", { name: /Stale overlapping chat/ })).not.toBeInTheDocument();
    expect(transport.mock.calls.filter(([c]) => c === "get_snapshot_v2")).toHaveLength(1);
  });

  it("clears each pending removal when disjoint terminal refreshes finish out of order", async () => {
    const older = deferred<unknown[]>(), newer = deferred<unknown[]>();
    let currentJobs: typeof fixture.job[] = [], executionCount = 0, refreshCount = 0;
    const transport = installTransport({ poll: async () => currentJobs, refresh: () => ++refreshCount === 1 ? older.promise : newer.promise,
      intents: async () => [{ actionId: "remove_chat_for_self", label: "Remove for me", requiresActor: false, descriptors: [deletionDescriptor] }],
      execute: async () => {
        const job = ++executionCount === 1 ? firstJob : secondJob;
        currentJobs = [...currentJobs, { ...job, status: "queued" }];
        return wireJob({ ...job, status: "queued" });
      }
    });
    render(<App />);
    await screen.findByText("First lossless target");
    for (const [index, chat] of [first, second].entries()) {
      fireEvent.click(navigation().getByRole("button", { name: new RegExp(chat.title) }));
      fireEvent.click(await screen.findByRole("button", { name: "Remove for me" }));
      fireEvent.click(await screen.findByRole("checkbox", { name: /deletes only my history and chat-list entry/i }));
      fireEvent.click(screen.getByRole("button", { name: "Remove chat for me" }));
      await screen.findByText("Waiting for Telegram to finish removing this chat…");
      currentJobs = currentJobs.map(completed);
      await act(async () => { await vi.advanceTimersByTimeAsync(700); });
      expect(transport.mock.calls.filter(([c]) => c === "refresh_chats_v2")).toHaveLength(index + 1);
    }
    await act(async () => newer.resolve([]));
    await act(async () => older.resolve([]));
    expect(navigation().queryByRole("button", { name: new RegExp(first.title) })).not.toBeInTheDocument();
    expect(navigation().queryByRole("button", { name: new RegExp(second.title) })).not.toBeInTheDocument();
    expect(screen.queryByText("Removing…")).not.toBeInTheDocument();
    expect(screen.queryByText("Waiting for Telegram to finish removing this chat…")).not.toBeInTheDocument();
    expect(transport.mock.calls.filter(([c]) => c === "get_snapshot_v2")).toHaveLength(1);
  });

  const ownIntent = { actionId: "delete_my_messages", label: "Delete my messages", requiresActor: false, descriptors: [deletionDescriptor] };

  it("reloads the selected refreshed chat's intent catalog without reloading unrelated chats", async () => {
    let currentJobs = [firstJob, secondJob], intentCount = 0, refreshCount = 0;
    const updatedCatalog = deferred<unknown[]>();
    const transport = installTransport({ jobs: currentJobs, poll: async () => currentJobs,
      refresh: async () => [wireChat(++refreshCount === 1 ? second : first)],
      intents: async () => ++intentCount === 1 ? [ownIntent] : updatedCatalog.promise });
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: new RegExp(first.title) }));
    await screen.findByRole("button", { name: "Delete my messages" });
    currentJobs = [firstJob, completed(secondJob)];
    await act(async () => { await vi.advanceTimersByTimeAsync(700); });
    expect(intentCount).toBe(1);
    expect(screen.getByRole("button", { name: "Delete my messages" })).toBeInTheDocument();
    currentJobs = [completed(firstJob), completed(secondJob)];
    await act(async () => { await vi.advanceTimersByTimeAsync(700); });
    await act(async () => updatedCatalog.resolve([{ ...ownIntent, descriptors: [{ ...deletionDescriptor, availability: "executable" }] }]));
    expect(await screen.findByRole("button", { name: "Delete my messages" })).toBeInTheDocument();
    expect(intentCount).toBe(2);
    // Publishing the loaded catalog must not recursively trigger another read.
    await act(async () => { await vi.advanceTimersByTimeAsync(700); });
    expect(intentCount).toBe(2);
    expect(transport.mock.calls.filter(([c]) => c === "get_snapshot_v2")).toHaveLength(1);
  });

  it("rejects an old record's intent catalog after a newer accepted refresh", async () => {
    const oldCatalog = deferred<unknown[]>();
    let intentCount = 0;
    const transport = installTransport({ jobs: [firstJob], poll: async () => [completed(firstJob)],
      refresh: async () => [{ ...wireChat(first), title: "Fresh permission record" }],
      intents: async () => ++intentCount === 1 ? oldCatalog.promise : [] });
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: new RegExp(first.title) }));
    await waitFor(() => expect(intentCount).toBe(1));
    await act(async () => { await vi.advanceTimersByTimeAsync(700); });
    expect(navigation().getByRole("button", { name: /Fresh permission record/ })).toBeInTheDocument();
    await act(async () => oldCatalog.resolve([ownIntent]));
    expect(screen.queryByRole("button", { name: "Delete my messages" })).not.toBeInTheDocument();
    expect(intentCount).toBe(2);
    expect(transport.mock.calls.filter(([c]) => c === "get_snapshot_v2")).toHaveLength(1);
  });
});

const otherSource = { ...fixture.context, scope: { ...fixture.context.scope, sourceId: "22222222-2222-4222-8222-222222222222" } };
const sourceMessage = { ...fixture.messages[0], preview: "Current source target", scope: otherSource.scope,
  ref: { ...fixture.messages[0].ref, scope: otherSource.scope }, conversation: { ...fixture.messages[0].conversation, scope: otherSource.scope } };
describe("late v2 responses across account and source changes", () => {
  beforeEach(() => { vi.mocked(invoke).mockReset(); });
  it.each([
    ["account", fixture.syntheticContext, fixture.messages[2]],
    ["source", otherSource, sourceMessage]
  ] as const)("discards a stale search and clears review when the %s changes", async (_field, nextContext, message) => {
    const late = deferred<FixtureMessage[]>();
    const transport = installTransport({ search: () => late.promise, switchContext: nextContext, switchMessages: [message] });
    render(<App />);
    fireEvent.click(await screen.findByText("First lossless target"));
    fireEvent.click(screen.getByRole("button", { name: /Review deletion/ }));
    const review = await screen.findByRole("dialog", { name: "Delete 2 messages for everyone?" });
    fireEvent.click(within(review).getByRole("button", { name: "Cancel" }));
    fireEvent.change(screen.getByPlaceholderText("Names, phrases, captions, or sensitive details"), { target: { value: "late" } });
    await waitFor(() => expect(transport.mock.calls.filter(([c]) => c === "search_messages_v2").length).toBeGreaterThan(1));
    fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
    fireEvent.click(await screen.findByRole("button", { name: "Save settings" }));
    await screen.findByText("Connection settings applied.");
    expect(screen.getByPlaceholderText("Names, phrases, captions, or sensitive details")).toHaveValue("");
    fireEvent.click(await screen.findByText(message.preview));
    await act(async () => late.resolve(fixture.messages.slice(0, 2)));
    expect(screen.getByText(message.preview).closest("article")).toHaveClass("is-selected");
    expect(screen.queryByText("Delete 2 messages for everyone?")).not.toBeInTheDocument();
    if (_field === "account") expect(screen.queryByText("First lossless target")).not.toBeInTheDocument();
  });

  it.each([
    ["account", fixture.syntheticContext, fixture.messages[2], false],
    ["source", otherSource, sourceMessage, false],
    ["account with failed save", fixture.syntheticContext, fixture.messages[2], true],
    ["source with failed save", otherSource, sourceMessage, true]
  ] as const)("does not publish stale settings after %s verification advances", async (_field, nextContext, message, failed) => {
    const saved = deferred<unknown>();
    let verified = false;
    vi.mocked(invoke).mockImplementation(async (command, args) => {
      const request = (args as { request: { context: unknown } }).request;
      if (command === "save_connection_settings_v2") return saved.promise;
      if (command === "get_connection_settings_v2") return { contractVersion: 2, context: request.context, payload: fixture.connectionSettings };
      if (command === "get_bootstrap_snapshot_v2" && !verified) return { contractVersion: 2, context: null, payload: {
        identity: { state: "pending" }, auth: { schema: "telegram.auth", version: 1, payload: { stage: "ready", hint: null, qrLink: null } },
        catalog: { phase: "idle", total: 0, processed: 0 }, chats: [], recentJobs: [], legacyHistory: []
      } };
      if (command === "get_bootstrap_snapshot_v2" || command === "get_snapshot_v2") {
        const next = wireSnapshot(nextContext);
        next.payload.chats = next.payload.chats.map(chat => ({ ...chat, scope: nextContext.scope }));
        return next;
      }
      if (command === "search_messages_v2") return { contractVersion: 2, context: nextContext, payload: { items: [wireMessage(message)], nextCursor: null, completion: "complete" } };
      if (command === "get_intents_v2") return { contractVersion: 2, context: nextContext, payload: [] };
      throw new Error(`Unexpected native boundary command: ${command}`);
    });
    render(<App />);
    await screen.findByRole("heading", { name: "Verifying Telegram account" });
    expect(screen.queryByText("Search every chat")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Connection settings" }));
    fireEvent.click(await screen.findByRole("button", { name: "Save settings" }));
    await waitFor(() => expect(vi.mocked(invoke).mock.calls.some(([c]) => c === "save_connection_settings_v2")).toBe(true));
    verified = true;
    fireEvent.click(await screen.findByText(message.preview, {}, { timeout: 2000 }));
    const discoveries = vi.mocked(invoke).mock.calls.filter(([c]) => c === "get_bootstrap_snapshot_v2").length;
    await act(async () => failed ? saved.reject({ code: "profile_in_use", retryAt: null }) : saved.resolve(wireSnapshot(fixture.context)));
    expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "get_bootstrap_snapshot_v2")).toHaveLength(discoveries);
    expect(screen.getByText(message.preview).closest("article")).toHaveClass("is-selected");
    expect(screen.queryByText("Connection settings applied.")).not.toBeInTheDocument();
    expect(vi.mocked(invoke).mock.calls.find(([c]) => c === "save_connection_settings_v2")?.[1]).toMatchObject({ request: { context: null } });
  });

  it.each(["refresh", "poll"])("ignores a stale %s after switching only the source", async operation => {
    const late = deferred<unknown[]>();
    const transport = installTransport({ jobs: [fixture.job], switchContext: otherSource, switchMessages: [sourceMessage],
      poll: operation === "poll" ? () => late.promise : async () => [{ ...fixture.job, status: "completed" }],
      refresh: operation === "refresh" ? () => late.promise : async () => [] });
    render(<App />);
    await screen.findByText("First lossless target");
    await waitFor(() => expect(transport.mock.calls.some(([c]) => c === (operation === "poll" ? "get_jobs_v2" : "refresh_chats_v2"))).toBe(true), { timeout: 2000 });
    fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
    fireEvent.click(await screen.findByRole("button", { name: "Save settings" }));
    await screen.findByText("Connection settings applied.");
    fireEvent.click(await screen.findByText(sourceMessage.preview));
    await act(async () => late.resolve(operation === "poll" ? [{ ...fixture.job, status: "completed" }] : []));
    expect(screen.getByText(sourceMessage.preview).closest("article")).toHaveClass("is-selected");
    if (operation === "poll") expect(transport.mock.calls.filter(([c]) => c === "refresh_chats_v2")).toEqual([]);
  });

  it("rejects an old source's intent catalog after settings publish a new source", async () => {
    const oldCatalog = deferred<unknown[]>();
    let intentCount = 0;
    installTransport({ switchContext: otherSource, switchMessages: [sourceMessage], intents: async () => ++intentCount === 1 ? oldCatalog.promise : [] });
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: new RegExp(fixture.chats[0].title) }));
    await waitFor(() => expect(intentCount).toBe(1));
    fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
    fireEvent.click(await screen.findByRole("button", { name: "Save settings" }));
    await screen.findByText("Connection settings applied.");
    fireEvent.click(await screen.findByRole("button", { name: new RegExp(fixture.chats[0].title) }));
    await waitFor(() => expect(intentCount).toBe(2));
    await act(async () => oldCatalog.resolve([{ actionId: "delete_my_messages", label: "Old source permission", requiresActor: false, descriptors: [deletionDescriptor] }]));
    expect(screen.queryByRole("button", { name: "Old source permission" })).not.toBeInTheDocument();
    expect(await screen.findByText(sourceMessage.preview)).toBeInTheDocument();
  });
});
