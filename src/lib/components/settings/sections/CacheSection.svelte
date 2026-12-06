<script lang="ts">
  import { onMount } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { RefreshCw } from "lucide-svelte";
  import SettingsGroup from "$lib/components/settings/ui/SettingsGroup.svelte";
  import SettingCard from "$lib/components/settings/ui/SettingCard.svelte";
  import SettingRow from "$lib/components/settings/ui/SettingRow.svelte";
  import { invoke } from "$lib/transport";
  import { isTauri } from "$lib/isTauri";
  import type { CacheStat } from "$lib/types";

  interface AuditProgress {
    done: number;
    total: number;
    ok: number;
    suspect: number;
    failed: number;
    downloaded: number;
    reused: number;
    current: string;
    status: string;
    reasons: string[];
  }

  interface AuditSummary {
    total: number;
    ok: number;
    suspect: number;
    failed: number;
    downloaded: number;
    reused: number;
  }

  interface AuditReport {
    summary: AuditSummary;
    report_path: string;
    json_path: string;
    generated_at: string;
  }

  let stats = $state<CacheStat[]>([]);
  let busy = $state<string | null>(null);
  let note = $state<string | null>(null);
  let loaded = $state(false);
  let auditing = $state(false);
  let auditProgress = $state<AuditProgress | null>(null);
  let auditReport = $state<AuditReport | null>(null);
  let auditError = $state<string | null>(null);
  let auditPct = $derived(
    auditProgress && auditProgress.total > 0
      ? Math.min(100, Math.round((auditProgress.done / auditProgress.total) * 100))
      : 0,
  );

  async function load() {
    try {
      stats = await invoke<CacheStat[]>("get_cache_stats");
      loaded = true;
    } catch (e) {
      console.error("load cache stats error:", e);
      note = "缓存统计加载失败";
      loaded = true;
    }
  }

  async function clearKind(kind: string) {
    busy = kind;
    note = null;
    try {
      const removed = await invoke<number>("clear_cache_kind", { kind });
      note = "已清除 " + removed + " 项";
      await load();
    } catch (e) {
      console.error("clear cache error:", e);
      note = "清除失败";
    } finally {
      busy = null;
    }
  }

  function formatBytes(bytes?: number | null): string {
    if (bytes == null) return "";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let value = bytes;
    let index = 0;
    while (value >= 1024 && index < units.length - 1) {
      value /= 1024;
      index += 1;
    }
    const digits = index === 0 || value >= 100 ? 0 : value >= 10 ? 1 : 2;
    return value.toFixed(digits) + units[index];
  }

  async function startAudit() {
    auditing = true;
    auditError = null;
    auditReport = null;
    auditProgress = null;
    try {
      await invoke("cache_audit_online_songs");
    } catch (e) {
      auditing = false;
      auditError = "启动缓存任务失败：" + String(e);
    }
  }

  async function openReport() {
    if (!auditReport) return;
    try {
      await invoke("reveal_local_file", { path: auditReport.report_path });
    } catch (e) {
      note = "打开报告失败：" + String(e);
    }
  }

  onMount(() => {
    void load();
    if (!isTauri) return;

    const offs: Promise<() => void>[] = [];
    offs.push(
      listen<AuditProgress>("vide:cache-audit-progress", (event) => {
        auditing = true;
        auditProgress = event.payload;
      }),
    );
    offs.push(
      listen<AuditReport>("vide:cache-audit-done", (event) => {
        auditing = false;
        auditProgress = null;
        auditReport = event.payload;
        void load();
      }),
    );
    offs.push(
      listen<string>("vide:cache-audit-error", (event) => {
        auditing = false;
        auditError = event.payload || "缓存任务失败";
      }),
    );

    return () => {
      for (const pending of offs) void pending.then((off) => off());
    };
  });
</script>

{#snippet actions()}
  <button class="btn-mini" onclick={() => void load()}>
    <RefreshCw size={12} />
    <span>刷新</span>
  </button>
{/snippet}

<SettingsGroup id="cache" title="缓存管理" actions={actions}>
  <SettingCard>
    {#each stats as stat (stat.kind)}
      <SettingRow label={stat.label}>
        <span class="amount">
          {stat.count}{stat.size != null ? "（" + formatBytes(stat.size) + "）" : ""}
        </span>
        <button
          class="clear-btn"
          disabled={busy === stat.kind}
          onclick={() => void clearKind(stat.kind)}
        >
          {busy === stat.kind ? "清除中…" : "清除"}
        </button>
      </SettingRow>
    {:else}
      <p class="hint">{loaded ? "暂无缓存" : "加载中…"}</p>
    {/each}
    {#if note}
      <p class="hint">{note}</p>
    {/if}
  </SettingCard>

  {#if isTauri}
    <SettingCard>
      <SettingRow label="在线歌曲批量缓存">
        <span class="amount">
          {#if auditing && auditProgress}
            {auditProgress.done} / {auditProgress.total}
          {:else if auditReport}
            {auditReport.summary.total} 首
          {:else}
            缓存全部在线歌曲并检查试听/异常
          {/if}
        </span>
        <button class="clear-btn" disabled={auditing} onclick={() => void startAudit()}>
          {auditing ? "缓存中…" : "开始缓存并审计"}
        </button>
      </SettingRow>

      {#if auditing && auditProgress}
        <div class="audit-bar">
          <div class="audit-fill" style="width: {auditPct}%"></div>
        </div>
        <p class="hint">
          {auditProgress.done}/{auditProgress.total} · 正常 {auditProgress.ok} · 可疑 {auditProgress.suspect} · 失败 {auditProgress.failed}
          {#if auditProgress.current}· {auditProgress.current}{/if}
        </p>
      {:else if auditing}
        <p class="hint">正在启动缓存任务…</p>
      {/if}

      {#if auditReport}
        <p class="hint">
          完成：共 {auditReport.summary.total} 首，正常 {auditReport.summary.ok}，可疑 {auditReport.summary.suspect}，失败 {auditReport.summary.failed}。
        </p>
        <div class="report-row">
          <span class="report-path" title={auditReport.report_path}>{auditReport.report_path}</span>
          <button class="clear-btn" onclick={() => void openReport()}>打开报告</button>
        </div>
      {/if}
      {#if auditError}
        <p class="hint">{auditError}</p>
      {/if}
    </SettingCard>
  {/if}
</SettingsGroup>

<style>
  .btn-mini {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 3px 9px;
    border: 1px solid var(--panel-border);
    border-radius: 6px;
    background: var(--color-base-200);
    color: var(--color-base-content);
    font-size: 11px;
    cursor: pointer;
  }
  .btn-mini:hover {
    border-color: var(--color-primary);
    color: var(--color-primary);
  }

  .amount {
    font-variant-numeric: tabular-nums;
    font-size: 12px;
    color: color-mix(in oklch, var(--color-base-content) 75%, transparent);
    white-space: nowrap;
  }

  .clear-btn {
    padding: 4px 12px;
    border: 1px solid var(--panel-border-strong, var(--panel-border));
    border-radius: 6px;
    background: var(--color-base-100);
    color: var(--color-base-content);
    font: inherit;
    font-size: 12px;
    cursor: pointer;
  }
  .clear-btn:hover:not(:disabled) {
    border-color: var(--color-primary);
    color: var(--color-primary);
  }
  .clear-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .hint {
    margin: 0;
    padding: 4px 0;
    font-size: 11px;
    color: color-mix(in oklch, var(--color-base-content) 55%, transparent);
  }

  .audit-bar {
    height: 4px;
    margin: 4px 0 2px;
    border-radius: 2px;
    background: var(--color-base-300);
    overflow: hidden;
  }
  .audit-fill {
    height: 100%;
    background: var(--color-primary);
    transition: width 0.2s;
  }

  .report-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding-top: 4px;
  }
  .report-path {
    flex: 1;
    min-width: 0;
    font-size: 10.5px;
    font-family: ui-monospace, monospace;
    color: color-mix(in oklch, var(--color-base-content) 60%, transparent);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    user-select: text;
  }

  @media (max-width: 560px) {
    .amount {
      flex: 1;
    }
  }
</style>
