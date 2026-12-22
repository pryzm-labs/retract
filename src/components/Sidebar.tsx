import { refKey } from "../providers/identity";
import { useState } from "react";
import {
  Archive,
  CircleHelp,
  CircleOff,
  ChevronRight,
  ChevronsUpDown,
  Inbox,
  LoaderCircle,
  MessagesSquare,
  MessageCircleOff,
  Search,
  Server,
  Settings2,
  ShieldCheck
} from "lucide-react";
import type { ChatSummary } from "../types";
import { BrandLogo } from "./BrandLogo";
import { Avatar, RoleIcon, roleLabel } from "./common";

export type ChatScope = "all" | "unanswered" | "empty" | "admin" | "archive" | "direct" | "servers" | "other";

export const categoryFilters: Record<Exclude<ChatScope, "all">, (chat: ChatSummary) => boolean> = {
  unanswered: chat => chat.conversationState === "never_replied",
  empty: chat => chat.conversationState === "empty",
  admin: chat => chat.capabilities.role !== "member",
  archive: chat => chat.archived,
  direct: chat => chat.discordNavigation?.category === "direct",
  servers: chat => chat.discordNavigation?.category === "server",
  other: chat => chat.discordNavigation?.category === "other"
};

export const maxCategoryConversations = 1000;
export const categoryLimitMessage = "For categories over 1,000 conversations, search All chats or choose a single conversation.";

interface SidebarProps {
  chats: ChatSummary[];
  selectedChatId: string | null;
  scope: ChatScope;
  chatQuery: string;
  accountLabel: string;
  provider: "telegram" | "discord";
  pendingRemovalChatIds: Set<string>;
  onChatQueryChange: (value: string) => void;
  onSelectChat: (id: string | null) => void;
  onScopeChange: (scope: ChatScope) => void;
  onOpenSettings: () => void;
  onOpenSources: () => void;
}

export function Sidebar({
  chats,
  selectedChatId,
  scope,
  chatQuery,
  accountLabel,
  provider,
  pendingRemovalChatIds,
  onChatQueryChange,
  onSelectChat,
  onScopeChange,
  onOpenSettings,
  onOpenSources
}: SidebarProps) {
  const lowered = chatQuery.trim().toLowerCase();
  const visibleChats = chats.filter((chat) => {
    if (scope !== "all" && !categoryFilters[scope](chat)) return false;
    return !lowered || [chat.title, chat.discordNavigation?.groupLabel, chat.discordNavigation?.detail]
      .some(value => value?.toLowerCase().includes(lowered));
  });
  const serverChats = provider === "discord" ? chats.filter(categoryFilters.servers) : [];
  const serverCount = new Set(serverChats.map(chat => chat.discordNavigation?.groupId ?? chat.discordNavigation?.groupLabel ?? refKey(chat.ref))).size;
  const categories = provider === "discord" ? [
    { key: "direct", icon: <MessagesSquare />, label: "Direct messages", count: chats.filter(categoryFilters.direct).length },
    { key: "servers", icon: <Server />, label: "Servers", count: serverCount, conversations: serverChats.length },
    { key: "other", icon: <CircleHelp />, label: "Unclassified", count: chats.filter(categoryFilters.other).length }
  ] as const : [
    { key: "unanswered", icon: <MessageCircleOff />, label: "No reply sent", count: chats.filter(categoryFilters.unanswered).length },
    { key: "empty", icon: <CircleOff />, label: "Empty", count: chats.filter(categoryFilters.empty).length },
    { key: "admin", icon: <ShieldCheck />, label: "Admin access", count: chats.filter(categoryFilters.admin).length },
    { key: "archive", icon: <Archive />, label: "Archive", count: chats.filter(categoryFilters.archive).length }
  ] as const;
  // Servers display a group count, but the query sends one reference per channel.
  const exceedsLimit = (category: typeof categories[number]) =>
    (category.key === "servers" ? category.conversations : category.count) > maxCategoryConversations;

  return (
    <aside className="sidebar" aria-label="Chat navigation">
      <div className="brand-row">
        <BrandLogo />
        <span className="brand-name">Retract</span>
        <span className="runtime-pill">{provider.toUpperCase()}</span>
      </div>

      <button className="account-switcher" type="button" aria-label="Switch data source" onClick={onOpenSources}>
        <Avatar name={accountLabel} seed={3} size={30} />
        <span className="account-copy">
          <strong>{accountLabel}</strong>
          <small>{provider === "discord" ? "Discord archive" : "Telegram account"}</small>
        </span>
        <ChevronsUpDown size={15} aria-hidden="true" />
      </button>

      <nav className="scope-nav" aria-label="Chat scopes">
        <ScopeButton icon={<Inbox />} label="All chats" count={chats.length} active={scope === "all" && selectedChatId === null} onClick={() => { onScopeChange("all"); onSelectChat(null); }} />
        {categories.map(category => (
          <ScopeButton key={category.key} icon={category.icon} label={category.label} count={category.count}
            disabled={exceedsLimit(category)} active={scope === category.key && selectedChatId === null}
            onClick={() => { onScopeChange(category.key); onSelectChat(null); }} />
        ))}
        {categories.some(exceedsLimit) && <small id="category-limit">{categoryLimitMessage}</small>}
      </nav>

      <div className="sidebar-section-heading">
        <span>{scopeHeading(scope)}</span>
        <button type="button" className="icon-button tiny" aria-label="Open connection settings" onClick={onOpenSettings}><Settings2 size={14} /></button>
      </div>

      {provider !== "discord" && <div className={`sidebar-context ${scope === "unanswered" || scope === "empty" ? "scope-guidance" : "capability-key"}`}>
        {scope === "unanswered" ? (
          <>
            <span>No messages sent by this account were found.</span>
            <span>Ambiguous admin and secret-chat histories are excluded.</span>
          </>
        ) : scope === "empty" ? (
          <>
            <span>No history was found for this account.</span>
            <span>Review each conversation before removing it.</span>
          </>
        ) : (
          <><span className="clearable-dot" aria-hidden="true" /><span>Full-history revoke available</span></>
        )}
      </div>}

      <label className="chat-search">
        <Search size={14} aria-hidden="true" />
        <input value={chatQuery} onChange={(event) => onChatQueryChange(event.target.value)} placeholder="Find a chat" aria-label="Find a chat" />
      </label>

      <div className="chat-list" aria-label="Chats">
        {provider === "discord"
          ? <DiscordChatGroups chats={visibleChats} selectedChatId={selectedChatId} pendingRemovalChatIds={pendingRemovalChatIds} onSelectChat={onSelectChat} expandGroups={Boolean(lowered)} />
          : visibleChats.map(chat => <ChatRow key={refKey(chat.ref)} chat={chat} selectedChatId={selectedChatId} removalPending={pendingRemovalChatIds.has(refKey(chat.ref))} onSelectChat={onSelectChat} />)}
        {visibleChats.length === 0 && <p className="empty-sidebar">No matching chats</p>}
      </div>
    </aside>
  );
}

function scopeHeading(scope: ChatScope): string {
  if (scope === "unanswered") return "NO REPLY SENT";
  if (scope === "empty") return "EMPTY CHATS";
  if (scope === "admin") return "MANAGED CHATS";
  if (scope === "archive") return "ARCHIVED";
  if (scope === "direct") return "DIRECT MESSAGES";
  if (scope === "servers") return "SERVERS";
  if (scope === "other") return "UNCLASSIFIED";
  return "CHATS";
}

function DiscordChatGroups({ chats, selectedChatId, pendingRemovalChatIds, onSelectChat, expandGroups }: Pick<SidebarProps, "selectedChatId" | "pendingRemovalChatIds" | "onSelectChat"> & { chats: ChatSummary[]; expandGroups: boolean }) {
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set(["direct"]));
  const direct = chats.filter(chat => chat.discordNavigation?.category === "direct");
  const other = chats.filter(chat => chat.discordNavigation?.category === "other" || !chat.discordNavigation);
  const servers = new Map<string, { label: string; chats: ChatSummary[] }>();
  for (const chat of chats.filter(item => item.discordNavigation?.category === "server")) {
    const key = chat.discordNavigation?.groupId ?? refKey(chat.ref);
    const label = chat.discordNavigation?.groupLabel ?? "Unknown server";
    const group = servers.get(key) ?? { label, chats: [] };
    group.chats.push(chat);
    servers.set(key, group);
  }
  const groups = [
    ...(direct.length ? [{ key: "direct", label: "Direct messages", chats: direct }] : []),
    ...[...servers].sort(([, a], [, b]) => a.label.localeCompare(b.label)).map(([key, group]) => ({ key: `server:${key}`, label: group.label, chats: group.chats })),
    ...(other.length ? [{ key: "other", label: "Unclassified", chats: other }] : [])
  ];
  const rows = (group: typeof groups[number]) => group.chats.map(chat => <ChatRow key={refKey(chat.ref)} chat={chat} selectedChatId={selectedChatId} removalPending={pendingRemovalChatIds.has(refKey(chat.ref))} onSelectChat={onSelectChat} discord />);
  return <>{groups.map(group => {
    const forcedOpen = expandGroups || group.chats.some(chat => refKey(chat.ref) === selectedChatId);
    const open = forcedOpen || expanded.has(group.key);
    return <section className="discord-chat-group" key={group.key}>
      <button type="button" aria-expanded={open} className={`discord-chat-group-heading discord-group-toggle ${open ? "is-open" : ""}`} aria-label={`${group.label} ${group.chats.length}`} onClick={() => {
        if (forcedOpen) return;
        setExpanded(current => { const next = new Set(current); if (next.has(group.key)) next.delete(group.key); else next.add(group.key); return next; });
      }}><ChevronRight className="discord-group-chevron" size={13} /><span>{group.label}</span><span>{group.chats.length.toLocaleString()}</span></button>
      {open && rows(group)}
    </section>;
  })}</>;
}

function ChatRow({ chat, selectedChatId, removalPending, onSelectChat, discord = false }: { chat: ChatSummary; selectedChatId: string | null; removalPending: boolean; onSelectChat: (id: string | null) => void; discord?: boolean }) {
  return <button type="button" className={`chat-row ${selectedChatId === refKey(chat.ref) ? "is-selected" : ""} ${removalPending ? "is-pending-removal" : ""}`}
    onClick={() => onSelectChat(refKey(chat.ref))} disabled={removalPending}>
    <Avatar name={chat.title} seed={chat.avatarSeed} size={34} />
    <span className="chat-copy">
      <span className="chat-title-line"><strong>{chat.title}</strong>
        {chat.capabilities.canClearForEveryone && !removalPending && <span className="clearable-dot" role="img" aria-label="Full-history revoke available" title="This chat can be cleared for everyone" />}
      </span>
      {removalPending ? <span className="role-line pending-removal-label"><LoaderCircle className="spin" size={12} />Removing…</span>
        : discord ? <span className="role-line discord-context-line">{chat.discordNavigation?.detail ?? "Discord chat"}</span>
          : <span className={`role-line role-${chat.capabilities.role}`}>
            {conversationLabel(chat) && <span className={`conversation-state state-${chat.conversationState}`}>{conversationLabel(chat)}</span>}
            {conversationLabel(chat) && <span aria-hidden="true">·</span>}
            <RoleIcon role={chat.capabilities.role} />{roleLabel(chat.capabilities.role)}
            {chat.memberCount ? ` · ${chat.memberCount.toLocaleString()}` : ""}
          </span>}
    </span>
  </button>;
}

function conversationLabel(chat: ChatSummary): string | null {
  if (chat.conversationState === "never_replied") return "No reply sent";
  if (chat.conversationState === "empty") return "Empty";
  if (chat.conversationState === "awaiting_reply") return "Waiting on you";
  return null;
}

function ScopeButton({ icon, label, count, active, onClick, disabled }: { disabled?: boolean; icon: React.ReactElement<{ size?: number }>; label: string; count: number; active: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      className={`scope-button ${active ? "is-active" : ""}`}
      disabled={disabled}
      aria-describedby={disabled ? "category-limit" : undefined}
      aria-label={`${label} ${count}`}
      onClick={onClick}
    >
      {icon}
      <span>{label}</span>
      <span className="scope-count">{count}</span>
    </button>
  );
}
