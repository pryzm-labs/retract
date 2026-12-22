import { fixtureContext, fixtureRef, fixtureChatId, fixtureMessageId } from "./demo";
import { testId, testJob } from "./test/v2-fixtures";
import { providerKey, uuid } from "./providers/identity";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "@retract/api";
import App from "./App";
import { fixtureApi } from "./api.fixture";
import type { AppSnapshot, ChatSummary, JobRecord, MessageSnapshot, SearchResponse } from "./types";

function expectSelectionCount(count: number) {
  const impact = screen.getByRole("complementary", { name: "Selection impact" });
  const total = impact.querySelector<HTMLElement>(".selection-total");
  expect(total).not.toBeNull();
  expect(within(total!).getByText(count.toLocaleString())).toBeInTheDocument();
  expect(within(total!).getByText(count === 1 ? "message selected" : "messages selected")).toBeInTheDocument();
}

const syntheticJob = testJob;

describe("Retract desktop UI", () => {
  beforeEach(async () => {
    await fixtureApi.resetFixtures();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("focused keeps failed privacy searches visibly unavailable", async () => {
    vi.spyOn(api, "search").mockRejectedValue(new Error("Search incomplete. Narrow the chat, date, or filters and try again."));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Privacy scan" }));
    const results = screen.getByRole("region", { name: "Search results" });
    await waitFor(() => expect(within(results).getByText(/Search incomplete/)).toBeVisible());
    expect(within(results).queryByText("No sensitive information found")).not.toBeInTheDocument();
  });

  it("focused never searches globally for an empty restricted category", async () => {
    const snapshot = await api.snapshot(fixtureContext);
    const sample = await api.search({ query: "", conversations: [], chatKinds: [], contentKinds: [], direction: "any", excludePinned: false, limit: 1 }, fixtureContext);
    snapshot.chats = snapshot.chats.map(chat => ({ ...chat, archived: false }));
    vi.spyOn(api, "snapshot").mockResolvedValue(snapshot);
    let finish: (value: SearchResponse) => void = () => {};
    let pendingSignal: AbortSignal | undefined;
    const search = vi.spyOn(api, "search").mockImplementation((_request, _context, signal) => {
      pendingSignal = signal;
      return new Promise(resolve => { finish = resolve; });
    });
    render(<App />);
    await waitFor(() => expect(search).toHaveBeenCalled());
    const calls = search.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: /^Archive/ }));
    expect(pendingSignal?.aborted).toBe(true);
    finish(sample);
    await new Promise(resolve => setTimeout(resolve, 250));
    expect(search).toHaveBeenCalledTimes(calls);
    expect(screen.getByText("No messages in this scope")).toBeVisible();
    expect(screen.queryByText(sample.messages[0].preview)).not.toBeInTheDocument();
  });

  it("stops a Telegram category search when a refresh takes it over 1,000 chats", async () => {
    const snapshot = await api.snapshot(fixtureContext);
    const chats = Array.from({ length: 1001 }, (_, index) => {
      const key = String(index + 1);
      return { ...snapshot.chats[0], id: fixtureChatId(key), ref: fixtureRef("conversation", key), archived: index < 1000 };
    });
    const updated = { ...chats[1000], archived: true };
    const job = syntheticJob("refresh", "running", { dirtyRefs: [updated.ref] });
    vi.spyOn(api, "bootstrapSnapshot").mockResolvedValue(snapshot);
    vi.spyOn(api, "snapshot").mockResolvedValue({ ...snapshot, chats, recentJobs: [job] });
    vi.spyOn(api, "jobs").mockResolvedValue([{ ...job, status: "completed" }]);
    vi.spyOn(api, "refreshChats").mockResolvedValue([updated]);
    const search = vi.spyOn(api, "search").mockResolvedValue({ messages: [], returned: 0, truncated: false, completion: "complete" });
    const flushSearch = () => act(() => vi.advanceTimersByTimeAsync(150));
    const lastConversations = () => search.mock.lastCall?.[0].conversations;
    vi.useFakeTimers();
    render(<App />);
    await act(() => vi.advanceTimersByTimeAsync(0));
    fireEvent.change(screen.getByLabelText("Find a chat"), { target: { value: "nonmatching" } });
    fireEvent.click(screen.getByRole("button", { name: "Archive 1000" }));
    await flushSearch();
    expect(lastConversations()).toHaveLength(1000);
    search.mockClear();
    await act(() => vi.advanceTimersByTimeAsync(700));
    await flushSearch();
    expect(search).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent(/1,000 conversations/);
    fireEvent.click(screen.getByRole("button", { name: "All chats 1001" }));
    await flushSearch();
    expect(lastConversations()).toEqual([]);
  });

  it.each(["resolve", "reject"])("focused ignores stale query %s after a newer filter search", async outcome => {
    const sample = await api.search({ query: "", conversations: [], chatKinds: [], contentKinds: [], direction: "any", excludePinned: false, limit: 1 }, fixtureContext);
    let finishOld: (value: SearchResponse) => void = () => {};
    let rejectOld: (error: Error) => void = () => {};
    let oldSignal: AbortSignal | undefined;
    const search = vi.spyOn(api, "search").mockImplementation((request, _context, signal) => {
      if (request.query === "old") {
        oldSignal = signal;
        return new Promise((resolve, reject) => { finishOld = resolve; rejectOld = reject; });
      }
      return Promise.resolve({ ...sample, messages: sample.messages.map(message => ({ ...message, preview: request.query === "new" ? `New ${request.direction} result` : "Initial result" })) });
    });
    render(<App />);
    await screen.findByText("Initial result");
    fireEvent.change(screen.getByRole("textbox", { name: "Search message history" }), { target: { value: "old" } });
    await waitFor(() => expect(search.mock.calls.some(([request]) => request.query === "old")).toBe(true));
    expect(screen.queryByText("Initial result")).not.toBeInTheDocument();
    fireEvent.change(screen.getByRole("textbox", { name: "Search message history" }), { target: { value: "new" } });
    fireEvent.click(screen.getByRole("button", { name: "Mine" }));
    await screen.findByText("New mine result");
    expect(oldSignal?.aborted).toBe(true);
    if (outcome === "reject") rejectOld(new Error("Obsolete search failed"));
    else finishOld({ ...sample, messages: sample.messages.map(message => ({ ...message, preview: "Obsolete result" })) });
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(screen.getByText("New mine result")).toBeVisible();
    expect(screen.queryByText(/Obsolete/)).not.toBeInTheDocument();
    expect(screen.queryByText("Search unavailable")).not.toBeInTheDocument();
  });

  it("focused keeps partial current findings selectable and labels incomplete coverage", async () => {
    const sample = await api.search({ query: "", conversations: [], chatKinds: [], contentKinds: [], direction: "any", excludePinned: false, limit: 1 }, fixtureContext);
    vi.spyOn(api, "search").mockResolvedValue({ ...sample, truncated: true, completion: "candidate_limit" });
    render(<App />);
    await screen.findByText(/candidate limit was reached/);
    expect(screen.getByText(/Showing up to the first 500 matches/)).toBeVisible();
    fireEvent.click(screen.getByLabelText(`Select message from ${sample.messages[0].senderName}`));
    expectSelectionCount(1);
    fireEvent.click(screen.getByRole("button", { name: "Review deletion" }));
    expect(await screen.findByRole("dialog")).toBeVisible();
  });

  it("never exposes fixture controls in the end-user shell", async () => {
    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    expect(screen.queryByText(/Safe demo/i)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Reset demo fixtures/i })).not.toBeInTheDocument();
  });

  it("fences Telegram work and skips reconnection when a Discord session is already ready", async () => {
    const telegramSnapshot = await api.snapshot(fixtureContext);
    const telegramSearch = api.search.bind(api);
    const telegramSnapshotRead = api.snapshot.bind(api);
    const sourceScope = { ...fixtureContext.scope, provider: providerKey("discord") };
    const discordContext = { ...fixtureContext, scope: sourceScope, sessionGeneration: testId("discord-session") };
    const source = { scope: sourceScope, accountLabel: "Archive Owner", username: "owner", importedAt: "2026-09-15T12:00:00Z", warningCount: 0 };
    const telegramChat = telegramSnapshot.chats[0];
    const discordChat = {
      ...telegramChat,
      scope: sourceScope,
      ref: {
        ...telegramChat.ref,
        scope: sourceScope,
        resource: { ...telegramChat.ref.resource, provider: sourceScope.provider }
      },
      title: "Discord cleanup"
    };
    const telegramMessage = (await telegramSearch({
      query: "", conversations: [], chatKinds: [], contentKinds: [], direction: "any",
      minDate: null, maxDate: null, excludePinned: false, privacyScan: false, limit: 1
    }, fixtureContext)).messages[0];
    const discordMessage = {
      ...telegramMessage,
      scope: sourceScope,
      ref: {
        ...telegramMessage.ref,
        scope: sourceScope,
        resource: { ...telegramMessage.ref.resource, provider: sourceScope.provider }
      },
      chatId: discordChat.id,
      preview: "Imported Discord message"
    };
    const discordBootstrap: AppSnapshot = {
      ...telegramSnapshot,
      context: discordContext,
      accountLabel: "Archive Owner",
      chats: [],
      catalog: { phase: "ready", total: 0, processed: 0 },
      safetyNotice: "Only exact messages from this archive are eligible."
    };
    const discordSnapshot: AppSnapshot = {
      ...discordBootstrap,
      chats: [discordChat],
      catalog: { phase: "ready", total: 1, processed: 1 }
    };
    const readyImport = {
      active: false,
      sources: [source],
      progress: null,
      importScope: null,
      retryAvailable: false,
      failureCode: null,
      warningDetails: []
    };
    let holdTelegramSearch = false;
    let rejectStaleSearch: ((reason: Error) => void) | null = null;

    vi.spyOn(api, "discordImport").mockResolvedValue(readyImport);
    vi.spyOn(api, "discordSession").mockResolvedValue({ state: "ready", accountId: "42", username: "owner", displayName: "Archive Owner", remembered: true });
    vi.spyOn(api, "discordBrowsers").mockResolvedValue([]);
    vi.spyOn(api, "snapshot").mockImplementation(context => context.scope.provider === sourceScope.provider
      ? Promise.resolve(discordSnapshot)
      : telegramSnapshotRead(context));
    vi.spyOn(api, "search").mockImplementation((request, context) => {
      if (context.scope.provider === sourceScope.provider) {
        return Promise.resolve(request.direction === "any"
          ? { messages: [discordMessage], returned: 1, truncated: false, completion: "complete" }
          : { messages: [], returned: 0, truncated: false, completion: "complete" });
      }
      if (holdTelegramSearch) return new Promise((_, reject) => { rejectStaleSearch = reject; });
      return telegramSearch(request, context);
    });
    vi.spyOn(api, "selectArchiveSource").mockImplementation(async () => {
      rejectStaleSearch?.(new Error("This action belongs to a different account or source."));
      await new Promise(resolve => window.setTimeout(resolve, 20));
      return discordBootstrap;
    });

    render(<App />);
    await screen.findByText("Search every chat");
    holdTelegramSearch = true;
    fireEvent.click(screen.getByRole("button", { name: "Others" }));
    await waitFor(() => expect(rejectStaleSearch).not.toBeNull());
    fireEvent.click(screen.getByRole("button", { name: "Switch data source" }));
    fireEvent.click(await screen.findByRole("button", { name: /Archive Owner/ }));

    expect(await screen.findByText("Imported Discord message")).toBeInTheDocument();
    expect(screen.queryByText("This action belongs to a different account or source.")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Anyone" })).toHaveClass("is-active");
    expect(screen.queryByRole("heading", { name: "Connect the matching Discord account" })).not.toBeInTheDocument();
  });

  it("rediscovers the native provider before listing imported Discord sources", async () => {
    const telegram = await api.bootstrapSnapshot();
    const telegramSnapshotRead = api.snapshot.bind(api);
    const sourceScope = { ...fixtureContext.scope, provider: providerKey("discord") };
    const discordContext = { ...fixtureContext, scope: sourceScope, sessionGeneration: testId("rediscovered-discord-session") };
    const discord: AppSnapshot = {
      ...telegram,
      context: discordContext,
      accountLabel: "Archive Owner",
      chats: [],
      catalog: { phase: "ready", total: 0, processed: 0 },
      safetyNotice: "Only exact messages from this archive are eligible.",
      auth: { stage: "ready" }
    };
    const source = { scope: sourceScope, accountLabel: "Archive Owner", username: "owner", importedAt: "2026-09-15T12:00:00Z", warningCount: 0 };
    const bootstrap = vi.spyOn(api, "bootstrapSnapshot")
      .mockResolvedValueOnce(telegram)
      .mockResolvedValue(discord);
    vi.spyOn(api, "snapshot").mockImplementation(context => context.scope.provider === sourceScope.provider
      ? Promise.resolve(discord)
      : telegramSnapshotRead(context));
    vi.spyOn(api, "discordImport").mockImplementation(context => context?.scope.provider === sourceScope.provider
      ? Promise.resolve({ active: false, sources: [source], progress: null, importScope: null, retryAvailable: false, failureCode: null, warningDetails: [] })
      : Promise.reject(new Error("This action belongs to a different account or source.")));

    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(screen.getByRole("button", { name: "Switch data source" }));

    expect(await screen.findByRole("button", { name: /Archive Owner/ })).toBeVisible();
    expect(bootstrap).toHaveBeenCalledTimes(2);
    expect(screen.queryByText("This action belongs to a different account or source.")).not.toBeInTheDocument();
  });

  it("recovers when native source selection completes before its response fails", async () => {
    const telegram = await api.bootstrapSnapshot();
    const telegramSnapshotRead = api.snapshot.bind(api);
    const sourceScope = { ...fixtureContext.scope, provider: providerKey("discord") };
    const discordContext = { ...fixtureContext, scope: sourceScope, sessionGeneration: testId("recovered-discord-session") };
    const discord: AppSnapshot = {
      ...telegram,
      context: discordContext,
      accountLabel: "Recovered Archive",
      chats: [],
      catalog: { phase: "ready", total: 0, processed: 0 },
      safetyNotice: "Only exact messages from this archive are eligible.",
      auth: { stage: "ready" }
    };
    const source = { scope: sourceScope, accountLabel: "Recovered Archive", username: "owner", importedAt: "2026-09-15T12:00:00Z", warningCount: 0 };
    let nativeSwitched = false;
    vi.spyOn(api, "bootstrapSnapshot").mockImplementation(async () => nativeSwitched ? discord : telegram);
    vi.spyOn(api, "snapshot").mockImplementation(context => context.scope.provider === sourceScope.provider
      ? Promise.resolve(discord)
      : telegramSnapshotRead(context));
    vi.spyOn(api, "discordImport").mockResolvedValue({ active: false, sources: [source], progress: null, importScope: null, retryAvailable: false, failureCode: null, warningDetails: [] });
    vi.spyOn(api, "discordSession").mockResolvedValue({ state: "ready", accountId: "42", username: "owner", displayName: "Recovered Archive", remembered: false });
    vi.spyOn(api, "discordBrowsers").mockResolvedValue([]);
    vi.spyOn(api, "selectArchiveSource").mockImplementation(async () => {
      nativeSwitched = true;
      throw new Error("This action belongs to a different account or source.");
    });

    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(screen.getByRole("button", { name: "Switch data source" }));
    fireEvent.click(await screen.findByRole("button", { name: /Recovered Archive/ }));

    expect(await screen.findByText("Discord archive")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Switch data source" })).toHaveTextContent("Recovered Archive");
    expect(screen.queryByText("This action belongs to a different account or source.")).not.toBeInTheDocument();
  });

  it("keeps legacy history review guidance accessible without blocking connection settings", async () => {
    const snapshot = await api.bootstrapSnapshot();
    const legacy = { id: testId("legacy-detail"), planId: testId("legacy-plan"), operation: "selected_messages" as const, status: "cancelled" as const,
      total: 9, deleted: 2, skipped: 3, failed: 4, nextBatch: 1,
      diagnostics: [{ code: "migration_requires_new_review" as const, message: "RAW_SECRET", retryAt: null }], createdAt: "2026-09-03T00:00:00Z", updatedAt: "2026-09-03T00:00:00Z" };
    const withHistory = { ...snapshot, legacyHistory: [legacy], recentJobs: [testJob("blocked-history", "blocked", { diagnostics: [{ code: "scope_mismatch", message: "RAW_SECRET", retryAt: null }] })] };
    vi.spyOn(api, "bootstrapSnapshot").mockResolvedValue(withHistory);
    vi.spyOn(api, "snapshot").mockResolvedValue(withHistory);
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: `View details for legacy cleanup ${legacy.id}` }));
    expect(screen.getByRole("dialog", { name: "Cleanup job details" })).toHaveTextContent("A new review is required");
    expect(document.body).not.toHaveTextContent("RAW_SECRET");
    fireEvent.click(screen.getByRole("button", { name: "Close job details" }));
    fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
    expect(await screen.findByRole("heading", { name: "Telegram connection" })).toBeInTheDocument();
  });

  it("leaves the password gate before the full Telegram catalog finishes loading", async () => {
    const demoSnapshot = await api.snapshot(fixtureContext);
    const demoSettings = await api.connectionSettings(fixtureContext);
    const waiting: AppSnapshot = {
      ...demoSnapshot,
      context: null, identity: { state: "unavailable" },
      catalog: { phase: "idle", total: 0, processed: 0 },
      chats: [],
      auth: { stage: "waiting_for_password", hint: "account password hint" }
    };
    const ready: AppSnapshot = {
      ...demoSnapshot,
      auth: { stage: "ready" }
    };
    let finishCatalog!: (snapshot: AppSnapshot) => void;
    const catalog = new Promise<AppSnapshot>((resolve) => { finishCatalog = resolve; });

    vi.spyOn(api, "snapshot").mockImplementation(() => catalog);
    vi.spyOn(api, "connectionSettings").mockResolvedValue(demoSettings);
    vi.spyOn(api, "bootstrapSnapshot").mockResolvedValue({ ...ready, catalog: { phase: "loading", total: 531, processed: 128 } }).mockResolvedValueOnce(waiting);
    vi.spyOn(api, "submitAuth").mockResolvedValue();

    render(<App />);
    expect(await screen.findByRole("heading", { name: "Two-step verification" })).toBeInTheDocument();
    expect(screen.getByText(/Telegram approved this device/)).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("Two-step verification password"), {
      target: { value: "correct horse battery staple" }
    });
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));

    expect(await screen.findByRole("heading", { name: "Preparing your workspace" })).toBeInTheDocument();
    expect(await screen.findByText("128 of 531 chats processed")).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Two-step verification" })).not.toBeInTheDocument();
    expect(api.submitAuth).toHaveBeenCalledWith("submit_password", "correct horse battery staple", null);

    finishCatalog(ready);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
  });

  it("makes role and effective admin authority visible", async () => {
    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    expect(screen.getByRole("img", { name: "Retract app logo" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Design Team/ }));
    expect(await screen.findByText("CHAT AUTHORITY")).toBeInTheDocument();
    expect(screen.getAllByText("Owner").length).toBeGreaterThan(0);
    expect(await screen.findByRole("button", { name: "Permanently delete group" })).toBeInTheDocument();
  });

  it("makes admin-wide message cleanup explicit before leave-and-remove", async () => {
    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Volunteer Archive/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Delete all possible history & leave group/ }));

    expect(await screen.findByRole("heading", { name: "Delete all possible history and leave “Volunteer Archive”?" })).toBeInTheDocument();
    expect(screen.getByText(/from every participant in this chat/)).toBeInTheDocument();
    expect(screen.getByText(/Rejected or protected messages will be reported/)).toBeInTheDocument();
    expect(document.querySelector(".plan-binding")?.textContent).toMatch(/every enumerated message ID and this chat/);
  });

  it("favors complete history cleanup when an admin leaves", async () => {
    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Neighborhood Exchange/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Clear all history & leave group/ }));

    expect(await screen.findByRole("heading", { name: "Clear all history and leave “Neighborhood Exchange”?" })).toBeInTheDocument();
    expect(screen.getByText(/complete history for everyone before leaving/)).toBeInTheDocument();
  });

  it("offers self-only removal for an empty DM when full revocation is unavailable", async () => {
    const now = new Date().toISOString();
    const queuedRemoval: JobRecord = {
      ...testJob("queued-removal", "queued"),
      id: testId("queued-removal"),
      planId: testId("self-only-plan"),
      dirtyRefs: [fixtureRef("conversation", "304")],
      status: "queued",
      total: 0,
      deleted: 0,
      skipped: 0,
      failed: 0,
      nextBatch: 0,
      retryAfterSeconds: null,
      errorCodes: [],
      createdAt: now,
      updatedAt: now
    };
    vi.spyOn(api, "execute").mockResolvedValueOnce(queuedRemoval);

    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Empty invite/ }));

    fireEvent.click(await screen.findByRole("button", { name: "Remove chat from my list" }));

    expect(await screen.findByRole("heading", { name: "Remove “Empty invite” from your chat list?" })).toBeInTheDocument();
    expect(screen.getByText(/other participant or group members keep their copies/i)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("checkbox", { name: /deletes only my history and chat-list entry/i }));
    fireEvent.click(screen.getByRole("button", { name: "Remove chat for me" }));

    expect(await screen.findByText("Waiting for Telegram to finish removing this chat…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Remove chat from my list" })).toBeDisabled();
    expect(screen.getByText("Removing…").closest("button")).toBeDisabled();
  });

  it("hides a completed chat removal without re-adding a stale targeted refresh", async () => {
    const emptyChat = (await api.snapshot(fixtureContext)).chats.find((chat) => chat.id === fixtureChatId("304"))!;
    const now = new Date().toISOString();
    vi.spyOn(api, "execute").mockResolvedValueOnce({
      ...testJob("completed-removal", "completed", { total: 0 }),
      id: testId("completed-removal"),
      planId: testId("self-only-plan"),
      dirtyRefs: [fixtureRef("conversation", "304")],
      status: "completed",
      total: 0,
      deleted: 0,
      skipped: 0,
      failed: 0,
      nextBatch: 0,
      retryAfterSeconds: null,
      errorCodes: [],
      createdAt: now,
      updatedAt: now
    });
    const targetedRefresh = vi.spyOn(api, "refreshChats").mockResolvedValueOnce([emptyChat]);

    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Empty invite/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Remove chat from my list" }));
    fireEvent.click(await screen.findByRole("checkbox", { name: /deletes only my history and chat-list entry/i }));
    fireEvent.click(screen.getByRole("button", { name: "Remove chat for me" }));

    await waitFor(() => expect(targetedRefresh).toHaveBeenCalledWith([fixtureRef("conversation", "304")], fixtureContext));
    expect(screen.queryByRole("button", { name: /Empty invite/ })).not.toBeInTheDocument();
  });

  it("offers a group-only action that preserves membership and other messages", async () => {
    render(<App />);
    expect(await screen.findByText("Search every chat")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Volunteer Archive/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Delete all my messages" }));

    expect(await screen.findByRole("heading", { name: "Delete all your messages from “Volunteer Archive”?" })).toBeInTheDocument();
    expect(screen.getByText(/Your membership and every other participant’s messages remain/)).toBeInTheDocument();
    expect(document.querySelector(".plan-binding")?.textContent).toMatch(/is frozen to your message IDs in this chat/);
  });

  it("does not restore a pending removal when its completed poll returns a stale chat", async () => {
    const emptyChat = (await api.snapshot(fixtureContext)).chats.find(chat => chat.id === fixtureChatId("304"))!;
    const queued = testJob("polled-removal", "queued", { total: 0, dirtyRefs: [emptyChat.ref] });
    vi.spyOn(api, "execute").mockResolvedValueOnce(queued);
    vi.spyOn(api, "jobs").mockResolvedValue([{ ...queued, status: "completed", startedAuthorized: true }]);
    const refresh = vi.spyOn(api, "refreshChats").mockResolvedValue([emptyChat]);
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Empty invite/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Remove chat from my list" }));
    fireEvent.click(await screen.findByRole("checkbox", { name: /deletes only my history and chat-list entry/i }));
    fireEvent.click(screen.getByRole("button", { name: "Remove chat for me" }));
    await screen.findByText("Waiting for Telegram to finish removing this chat…");
    await waitFor(() => expect(refresh).toHaveBeenCalledWith([emptyChat.ref], fixtureContext), { timeout: 2000 });
    await waitFor(() => expect(screen.queryByRole("button", { name: /Empty invite/ })).not.toBeInTheDocument());
  });

  it("retries initial bootstrap failure including the scoped settings read", async () => {
    vi.spyOn(api, "bootstrapSnapshot").mockRejectedValueOnce(new Error("Initial connection failed"));
    const settings = vi.spyOn(api, "connectionSettings");
    render(<App />);
    await screen.findByText("Initial connection failed");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("Search every chat");
    expect(settings).toHaveBeenCalledWith(fixtureContext);
  });

  it("shows an impact review before any deletion call", async () => {
    render(<App />);
    await screen.findByText("Search every chat");
    const message = await screen.findByText("Passport scan for the apartment application");
    fireEvent.click(message);
    const review = screen.getByRole("button", { name: /Review deletion/ });
    await waitFor(() => expect(review).toBeEnabled());
    fireEvent.click(review);
    expect(await screen.findByText("Delete 1 message for everyone?")).toBeInTheDocument();
    expect(screen.getByText(/accepted Telegram deletions cannot be undone/)).toBeInTheDocument();
    expect(screen.getByText(/macOS will show the exact frozen target/i)).toBeInTheDocument();
  });

  it("selects and clears every visible message in a Telegram album atomically", async () => {
    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(await screen.findByText("cedar_research_notes.pdf · 4.8 MB"));

    expectSelectionCount(2);
    expect(screen.getByText("cedar_research_notes.pdf · 4.8 MB").closest("article"))
      .toHaveClass("is-selected");
    expect(screen.getByText("Whiteboard with customer email list").closest("article"))
      .toHaveClass("is-selected");

    fireEvent.click(screen.getByText("Whiteboard with customer email list"));
    expectSelectionCount(0);
  });

  it("retains a selected text result when the Media filter hides it", async () => {
    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(await screen.findByText("Project Cedar launch credentials moved to the vault."));

    fireEvent.click(screen.getByRole("button", { name: "Media" }));

    expect(await screen.findByText("1 selection outside this result view")).toBeInTheDocument();
    expect(screen.queryByText("Project Cedar launch credentials moved to the vault.")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Review deletion/ })).toBeEnabled();

    fireEvent.click(screen.getByRole("button", { name: "Clear all" }));
    expectSelectionCount(0);
    expect(screen.queryByText(/selection outside this result view/)).not.toBeInTheDocument();
  });

  it("rejects a stale search response that resolves after the current query", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const firstMessage: MessageSnapshot = {
        scope: fixtureContext.scope,
        ref: fixtureRef("content", "-1001", "9101"),
        actorRef: fixtureRef("actor", "42"),
        chatId: fixtureChatId("-1001"),
        messageId: fixtureMessageId("-1001", "9101"),
        senderId: uuid<"ActorId">(fixtureRef("actor", "42").id),
        senderName: "Synthetic Sender",
        sentAt: "2026-01-01T10:00:00.000Z",
        isOutgoing: true,
        contentKind: "text",
        preview: "First stale result",
        privacyFindings: [],
        albumId: null,
        isPinned: false,
        deletionReach: "everyone"
      };
      const secondMessage: MessageSnapshot = {
        ...firstMessage,
        ref: fixtureRef("content", "-1001", "9102"),
        messageId: fixtureMessageId("-1001", "9102"),
        preview: "Second current result"
      };
      let resolveFirst!: (response: SearchResponse) => void;
      let resolveSecond!: (response: SearchResponse) => void;
      const firstResponse = new Promise<SearchResponse>((resolve) => { resolveFirst = resolve; });
      const secondResponse = new Promise<SearchResponse>((resolve) => { resolveSecond = resolve; });
      const search = vi.spyOn(api, "search")
        .mockImplementationOnce(() => firstResponse)
        .mockImplementationOnce(() => secondResponse);

      render(<App />);
      await screen.findByText("Search every chat");
      const query = screen.getByRole("textbox", { name: "Search message history" });

      fireEvent.change(query, { target: { value: "first query" } });
      await vi.advanceTimersByTimeAsync(120);
      await waitFor(() => expect(search).toHaveBeenCalledTimes(1));

      fireEvent.change(query, { target: { value: "second query" } });
      await vi.advanceTimersByTimeAsync(120);
      await waitFor(() => expect(search).toHaveBeenCalledTimes(2));

      resolveSecond({ messages: [secondMessage], returned: 1, truncated: false, completion: "complete" });
      expect(await screen.findByText("Second current result")).toBeInTheDocument();
      expect(screen.queryByText("First stale result")).not.toBeInTheDocument();

      resolveFirst({ messages: [firstMessage], returned: 1, truncated: false, completion: "complete" });
      await vi.advanceTimersByTimeAsync(0);
      expect(screen.getByText("Second current result")).toBeInTheDocument();
      expect(screen.queryByText("First stale result")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("authorizes a reviewed multi-chat plan before execution and not when Escape cancels", async () => {
    const prepareSelection = vi.spyOn(api, "prepareSelection");
    const authorizePlan = vi.spyOn(api, "authorizePlan");
    const execute = vi.spyOn(api, "execute").mockResolvedValue({
      ...testJob("synthetic-job", "queued"),
      id: testId("synthetic-job"),
      planId: testId("synthetic-plan"),
      dirtyRefs: [fixtureRef("conversation", "-1001"), fixtureRef("conversation", "101")],
      status: "queued",
      total: 2,
      deleted: 0,
      skipped: 0,
      failed: 0,
      nextBatch: 0,
      retryAfterSeconds: null,
      errorCodes: [],
      createdAt: "2026-01-01T10:00:00.000Z",
      updatedAt: "2026-01-01T10:00:00.000Z"
    });

    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(await screen.findByText("Project Cedar launch credentials moved to the vault."));
    fireEvent.click(screen.getByText("Passport scan for the apartment application"));
    fireEvent.click(screen.getByRole("button", { name: /Review deletion/ }));

    expect(await screen.findByRole("heading", { name: "Delete 2 messages for everyone?" })).toBeInTheDocument();
    expect(prepareSelection).toHaveBeenCalledWith([
      fixtureRef("content", "-1001", "11"),
      fixtureRef("content", "101", "2")
    ], fixtureContext);
    expect(prepareSelection).toHaveBeenCalledTimes(1);
    expect(authorizePlan).not.toHaveBeenCalled();
    expect(execute).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("checkbox", { name: /accepted Telegram deletions cannot be undone/ }));
    fireEvent.click(screen.getByRole("button", { name: "Delete for everyone" }));

    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(authorizePlan).toHaveBeenCalledTimes(1);
    const reviewedPlan = await vi.mocked(prepareSelection).mock.results[0].value;
    expect(authorizePlan.mock.calls[0][0]).toBe(reviewedPlan);
    expect(execute).toHaveBeenCalledTimes(1);
    expect(execute.mock.calls[0][0]).toBe(reviewedPlan);
    expect(execute).toHaveBeenCalledWith(reviewedPlan, true, null);
    expect(vi.mocked(api.authorizePlan).mock.invocationCallOrder[0])
      .toBeLessThan(vi.mocked(api.execute).mock.invocationCallOrder[0]);
    expect(prepareSelection).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByText("Whiteboard with customer email list"));
    fireEvent.click(screen.getByRole("button", { name: /Review deletion/ }));
    const secondDialog = await screen.findByRole("dialog");
    fireEvent(secondDialog, new Event("cancel", { cancelable: true }));

    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(authorizePlan).toHaveBeenCalledTimes(1);
    expect(execute).toHaveBeenCalledTimes(1);
  });

  it("keeps new selections actionable while a completed cleanup refreshes in the background", async () => {
    let finishRefresh!: (chats: ChatSummary[]) => void;
    const refresh = new Promise<ChatSummary[]>((resolve) => { finishRefresh = resolve; });
    const targetedRefresh = vi.spyOn(api, "refreshChats").mockImplementationOnce(() => refresh);
    const globalRefresh = vi.spyOn(api, "snapshot");
    const nativeAuthorization = vi.spyOn(api, "authorizePlan");

    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(await screen.findByText("Passport scan for the apartment application"));
    const review = screen.getByRole("button", { name: /Review deletion/ });
    await waitFor(() => expect(review).toBeEnabled());
    fireEvent.click(review);
    const dialog = await screen.findByRole("dialog", { name: "Delete 1 message for everyone?" });
    fireEvent.click(await within(dialog).findByRole("checkbox", { name: /accepted Telegram deletions cannot be undone/ }));
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete for everyone" }));

    expect(await screen.findByText("Syncing cleanup…")).toBeInTheDocument();
    expect(nativeAuthorization).toHaveBeenCalledTimes(1);
    expect(targetedRefresh).toHaveBeenCalledTimes(1);
    // The initial verified catalog is the only global read; cleanup stays targeted.
    expect(globalRefresh).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByText("Project Cedar launch credentials moved to the vault."));
    expect(screen.getByRole("button", { name: /Review deletion/ })).toBeEnabled();

    finishRefresh([]);
    await waitFor(() => expect(screen.queryByText("Syncing cleanup…")).not.toBeInTheDocument());
  });

  it("shortlists chats with no reply and confirmed-empty chats", async () => {
    render(<App />);
    await screen.findByText("Search every chat");

    fireEvent.click(screen.getByRole("button", { name: /^No reply sent 1$/ }));
    expect(await screen.findByRole("button", { name: /Prize Support/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Maya Chen/ })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /^Empty 1$/ }));
    expect(await screen.findByRole("button", { name: /Empty invite/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Prize Support/ })).not.toBeInTheDocument();
  });

  it("runs a local privacy scan and labels why a message matched", async () => {
    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(screen.getByRole("button", { name: "Privacy scan" }));
    expect(await screen.findByText(/Backup contact person@example.com/)).toBeInTheDocument();
    expect(screen.getByText("Email")).toBeInTheDocument();
    expect(screen.getByText("Crypto wallet")).toBeInTheDocument();
    expect(screen.getByText(/pixels inside photos and external copies are not inspected/i)).toBeInTheDocument();
  });

  it("polls an active cleanup through its terminal state and then stops polling", async () => {
    const initial = await api.snapshot(fixtureContext);
    const running = syntheticJob("polling-job", "running", {
      deleted: 2,
      nextBatch: 1,
    });
    const completed = syntheticJob("polling-job", "completed", {
      deleted: 9,
      nextBatch: 3,
    });
    vi.spyOn(api, "snapshot").mockResolvedValue({
      ...initial,
      recentJobs: [running],
    });
    const jobs = vi.spyOn(api, "jobs").mockResolvedValue([completed]);
    vi.useFakeTimers({ shouldAdvanceTime: true });

    render(<App />);
    expect(await screen.findByText("running · 2 deleted")).toBeInTheDocument();

    await vi.advanceTimersByTimeAsync(700);
    expect(await screen.findByText("completed · 9 deleted")).toBeInTheDocument();
    expect(jobs).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(2_100);
    expect(jobs).toHaveBeenCalledTimes(1);
  });

  it("cancels the exact active job once and renders the refreshed terminal record", async () => {
    const initial = await api.snapshot(fixtureContext);
    const queued = syntheticJob("cancel-exact-job", "queued");
    const cancelled = syntheticJob("cancel-exact-job", "cancelled", {
      skipped: 9,
      errorCodes: ["synthetic_cancelled"],
    });
    vi.spyOn(api, "snapshot").mockResolvedValue({
      ...initial,
      recentJobs: [queued],
    });
    const cancelJob = vi.spyOn(api, "cancelJob").mockResolvedValue(cancelled);
    const jobs = vi.spyOn(api, "jobs").mockResolvedValue([cancelled]);
    vi.useFakeTimers({ shouldAdvanceTime: true });

    render(<App />);
    const row = await screen.findByRole("group", {
      name: `Cleanup job ${testId("cancel-exact-job")}`,
    });
    fireEvent.click(within(row).getByRole("button", { name: "Cancel" }));

    expect(await screen.findByText("cancelled")).toBeInTheDocument();
    expect(cancelJob).toHaveBeenCalledTimes(1);
    expect(cancelJob).toHaveBeenCalledWith(testId("cancel-exact-job"), fixtureContext);
    expect(jobs).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "Cancel" })).not.toBeInTheDocument();
  });

  it("clears the active-job polling timer when the app unmounts", async () => {
    const initial = await api.snapshot(fixtureContext);
    vi.spyOn(api, "snapshot").mockResolvedValue({
      ...initial,
      recentJobs: [syntheticJob("unmounted-job", "running")],
    });
    const jobs = vi.spyOn(api, "jobs");
    vi.useFakeTimers({ shouldAdvanceTime: true });

    const { unmount } = render(<App />);
    expect(await screen.findByText("running")).toBeInTheDocument();
    unmount();

    await vi.advanceTimersByTimeAsync(1_400);
    expect(jobs).not.toHaveBeenCalled();
  });

  it("opens end-user connection settings from the sidebar", async () => {
    render(<App />);
    await screen.findByText("Search every chat");
    fireEvent.click(screen.getByRole("button", { name: "Open connection settings" }));
    expect(await screen.findByRole("heading", { name: "Telegram connection" })).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("This build does not include the reviewed TDLib engine");
    expect(screen.getByRole("button", { name: "Save settings" })).toBeDisabled();
  });
});
