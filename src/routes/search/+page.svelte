<script lang="ts">
  import { invoke } from "$lib/transport";
  import { onMount, untrack } from "svelte";
  import { page } from "$app/stores";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { Search, History, Play, Loader, X, Tag as TagIcon, Info, Download } from "lucide-svelte";
  import { player } from "$lib/stores/player.svelte";
  import { searchStore } from "$lib/stores/search.svelte";
  import { searchPage } from "$lib/stores/searchPage.svelte";
  import { ColumnLayout } from "$lib/table/columnLayout.svelte";
  import type { TableColumnDef } from "$lib/table/columns";
  import ContextMenu from "$lib/components/song/ContextMenu.svelte";
  import ConfirmDialog from "$lib/ui/ConfirmDialog.svelte";
  import type { MenuItem } from "$lib/ui/menu";
  import TagEditor from "$lib/components/tag/TagEditor.svelte";
  import MultiTagEditor from "$lib/components/song/MultiTagEditor.svelte";
  import { isTauri } from "$lib/isTauri";
  import {
    downloadTarget as remoteDownloadTarget,
    getPlaybackTarget,
    isRemoteMode,
    remoteImageUrl,
  } from "$lib/transport";
  import { platform } from "$lib/platform.svelte";
  import { SelectionStore } from "$lib/library/selection.svelte";
  import MobileSearchList from "$lib/components/library/MobileSearchList.svelte";
  import MenuSheet from "$lib/ui/MenuSheet.svelte";
  import { open, save } from "@tauri-apps/plugin-dialog";
  import { downloadManyWeb } from "$lib/download";
  import { formatDuration } from "$lib/songDisplay";
  import { loadClientState, saveClientState } from "$lib/clientState";
  import type { PlaybackStatus, PluginState, SearchResultItem, Song, Tag as SongTag } from "$lib/types";

  let pluginState = $state<PluginState | null>(null);
  let editingSong = $state<Song | null>(null);
  let playingKey = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  let clearHistoryOpen = $state(false);
  let menu = $state<{ x: number; y: number; item: SearchResultItem } | null>(null);
  let sheetOpen = $state(false);
  let sheetItem = $state<SearchResultItem | null>(null);
  const selection = new SelectionStore<SearchResultItem>(
    (item) => item.platform + ":" + item.source_id,
  );
  let bulkTagSongs = $state<Song[] | null>(null);
  let tagsByKey = $state<Record<string, SongTag[]>>({});
  let editingItemKey = $state<string | null>(null);

  const SEARCH_COLUMNS_KEY = "search.columns.v2";
  const SEARCH_COLUMNS: TableColumnDef[] = [
    { id: "index", label: "#", defWidth: 40, min: 40, fixed: true },
    { id: "title", label: "名称", defWidth: 300, min: 120 },
    { id: "tag", label: "标签", defWidth: 160, min: 80 },
    { id: "artist", label: "歌手", defWidth: 130, min: 80 },
    { id: "album", label: "专辑", defWidth: 140, min: 80 },
    { id: "duration", label: "时长", defWidth: 52, min: 52, fixed: true },
  ];
  // Same column layout engine as the library table, so resize/reorder/hide
  // behave identically on both tables.
  const layout = new ColumnLayout(SEARCH_COLUMNS, SEARCH_COLUMNS_KEY);
  let columnMenu = $state<{ x: number; y: number } | null>(null);
  let columnMenuItems = $state<MenuItem[]>([]);
  let columns = $derived(layout.visible());
  let resultsEl = $state<HTMLDivElement | null>(null);
  let dragColumn = $state<string | null>(null);

  function startColumnDrag(e: DragEvent, id: string) {
    dragColumn = id;
    e.dataTransfer?.setData("text/plain", id);
    if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
  }

  function dragColumnOver(e: DragEvent, id: string) {
    e.preventDefault();
    if (dragColumn && dragColumn !== id) {
      (e.currentTarget as HTMLElement).classList.add("drop-target");
    }
  }

  function dragColumnLeave(e: DragEvent) {
    (e.currentTarget as HTMLElement).classList.remove("drop-target");
  }

  function dropColumn(e: DragEvent, targetId: string) {
    e.preventDefault();
    (e.currentTarget as HTMLElement).classList.remove("drop-target");
    const sourceId = dragColumn;
    dragColumn = null;
    if (!sourceId || sourceId === targetId) return;
    layout.move(sourceId, targetId);
  }

  function endColumnDrag() {
    dragColumn = null;
  }

  function columnWidth(id: string): number {
    return layout.widthOf(id);
  }

  function columnStyle(id: string): string {
    return "flex:0 0 " + columnWidth(id) + "px;width:" + columnWidth(id) + "px;min-width:0;";
  }

  function openColumnMenu(e: MouseEvent) {
    e.preventDefault();
    const canHide = layout.visibleIds().length > 1;
    columnMenuItems = SEARCH_COLUMNS.map((def) => {
      const shown = layout.prefs.visibility[def.id] !== false;
      return {
        label: (shown ? "✓ " : "   ") + def.label,
        disabled: shown && !canHide,
        action: () => layout.toggleVisibility(def.id),
      };
    });
    columnMenu = { x: e.clientX, y: e.clientY };
  }

  $effect(() => {
    const el = resultsEl;
    if (!el) return;
    const run = () => untrack(() => layout.fitToWidth(el.clientWidth));
    const observer = new ResizeObserver(run);
    observer.observe(el);
    run();
    return () => observer.disconnect();
  });

  async function loadSearchColumns() {
    await layout.load();
  }

  function startColumnResize(e: PointerEvent, def: TableColumnDef) {
    e.preventDefault();
    e.stopPropagation();
    const startX = e.clientX;
    const startWidth = columnWidth(def.id);
    function move(event: PointerEvent) {
      layout.setWidth(def.id, startWidth + event.clientX - startX);
    }
    function up() {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    }
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  }

  function keyOf(item: SearchResultItem) {
    return item.platform + ":" + item.source_id;
  }
  function selectedItems(): SearchResultItem[] {
    return selection.items(searchPage.results);
  }
  function clearSearchSelection() {
    selection.clear();
  }
  function onSearchRowClick(item: SearchResultItem, index: number, e: MouseEvent) {
    if (e.ctrlKey || e.metaKey) {
      selection.toggle(item, index);
      return;
    }
    if (e.shiftKey) {
      selection.selectRange(searchPage.results, index);
      return;
    }
    if (selection.size > 0) clearSearchSelection();
    void playResult(item);
  }
  function onSearchRowContext(item: SearchResultItem, index: number, e: MouseEvent) {
    if (!selection.has(item)) {
      selection.setKeys([keyOf(item)]);
      selection.anchor = index;
    }
    openMenu(e, item);
  }

  /** Touch: long-press enters selection mode and selects the row. */
  function onSearchLongPress(item: SearchResultItem, index: number) {
    if (!selection.has(item)) selection.setChecked(item, true, index);
    selection.anchor = index;
  }

  /** Touch tap: toggle while selecting, otherwise play. */
  function onSearchPress(item: SearchResultItem, index: number) {
    if (selection.size > 0) selection.toggle(item, index);
    else void playResult(item);
  }

  function openSheet(item: SearchResultItem) {
    sheetItem = item;
    sheetOpen = true;
  }

  function openBulkSheet() {
    const first = selectedItems()[0];
    if (!first) return;
    openSheet(first);
  }
  async function resolveSelected(): Promise<Song[]> {
    const songs: Song[] = [];
    for (const item of selectedItems()) {
      try {
        songs.push(await invoke<Song>("resolve_song", { platform: item.platform, sourceId: item.source_id }));
      } catch {
        /* skip unresolvable */
      }
    }
    return songs;
  }
  async function bulkSearchTag() {
    const songs = await resolveSelected();
    menu = null;
    if (songs.length > 0) bulkTagSongs = songs;
  }
  async function bulkSearchDownload() {
    const songs = await resolveSelected();
    menu = null;
    if (songs.length === 0) return;
    if (!isTauri) {
      await downloadManyWeb(songs.map((song) => ({ id: song.id, title: song.title })));
      clearSearchSelection();
      return;
    }
    const directory = await open({ directory: true, multiple: false });
    if (!directory || Array.isArray(directory)) return;
    for (const song of songs) {
      const destination = directory + "/" + song.title.replace(/[\\/:*?"<>|]/g, "_") + ".mp3";
      if (isRemoteMode()) {
        const target = remoteDownloadTarget(song.id);
        if (!target) continue;
        await invoke("download_remote_to_path", { url: target.url, headers: target.headers, path: destination });
      } else {
        await invoke("download_song_to_path", { id: song.id, path: destination });
      }
    }
    clearSearchSelection();
  }

  const platformLabels: Record<string, string> = {
    netease: "网易云",
    tencent: "QQ音乐",
    kugou: "酷狗",
    kuwo: "酷我",
    bilibili: "Bilibili",
    youtube: "YouTube",
    soundcloud: "SoundCloud",
  };

  function platformLabel(id: string): string {
    return platformLabels[id] ?? id;
  }

  function platformsFrom(state: PluginState | null): { id: string; label: string }[] {
    const ids = new Set<string>();
    for (const route of state?.routes ?? []) {
      if (route.capability !== "search") continue;
      if (route.providers.some((provider) => provider.enabled)) {
        ids.add(route.platform);
      }
    }
    return [...ids].sort().map((id) => ({ id, label: platformLabel(id) }));
  }

  let platforms = $derived(platformsFrom(pluginState));

  // "Load more" instead of pages: the result set is fetched once (limit 60),
  // so paging is purely a rendering decision.
  const PAGE_STEP = 20;
  let visibleCount = $state(PAGE_STEP);
  let visibleResults = $derived(searchPage.results.slice(0, visibleCount));
  let hasMore = $derived(visibleCount < searchPage.results.length);

  function loadMore() {
    visibleCount = Math.min(searchPage.results.length, visibleCount + PAGE_STEP);
  }

  // Infinite scroll: both the phone list and the desktop page reveal the next
  // slice automatically; the guard prevents one gesture from skipping pages.
  let autoLoading = false;
  function autoLoadMore() {
    if (!hasMore || autoLoading) return;
    autoLoading = true;
    loadMore();
    setTimeout(() => (autoLoading = false), 250);
  }

  let viewEl = $state<HTMLDivElement | null>(null);
  function onViewScroll() {
    if (!viewEl) return;
    if (viewEl.scrollHeight - viewEl.scrollTop - viewEl.clientHeight < 300) {
      autoLoadMore();
    }
  }

  // Desktop: if the first slice does not fill the viewport there is nothing to
  // scroll, so reveal another slice until the page can scroll (or is done).
  $effect(() => {
    const _count = visibleResults.length;
    if (platform.mobileUI || !hasMore || !viewEl) return;
    queueMicrotask(() => {
      if (viewEl && viewEl.scrollHeight <= viewEl.clientHeight + 40) {
        autoLoadMore();
      }
    });
  });

  function isHttpUrl(value: string): boolean {
    try {
      const url = new URL(value);
      return url.protocol === "http:" || url.protocol === "https:";
    } catch {
      return false;
    }
  }

  async function loadPlatforms() {
    try {
      pluginState = await invoke<PluginState>("get_plugin_state");
    } catch (e) {
      console.error("load plugin platforms error:", e);
      pluginState = null;
    }
    const list = platformsFrom(pluginState);
    if (list.length === 0) return;

    // Reopen on the platform the user last searched with. The store lives for
    // the app session; this restores it after a restart.
    if (!searchPage.activePlatform) {
      const saved = await loadClientState<string>("search.platform");
      if (saved && list.some((item) => item.id === saved)) {
        searchPage.activePlatform = saved;
      }
    }

    if (!list.some((item) => item.id === searchPage.activePlatform)) {
      searchPage.activePlatform = list[0].id;
    }
  }

  onMount(() => {
    const handler = () => void doSearch();
    window.addEventListener("vide:online-search", handler);
    return () => {
      window.removeEventListener("vide:online-search", handler);
      // Persist a pending column-width change before leaving the page.
      layout.flush();
    };
  });

  onMount(async () => {
    void loadSearchColumns();
    await loadPlatforms();
    const q = $page.url.searchParams.get("q");
    if (q && q !== searchPage.query) {
      searchPage.query = q;
      await doSearch();
    } else if (q && !searchPage.searched) {
      await doSearch();
    }
  });

  async function doSearch() {
    const q = searchPage.query.trim();
    if (!q) return;
    void searchStore.add(q);
    searchPage.loading = true;
    searchPage.error = null;
    actionError = null;
    searchPage.results = [];
    searchPage.searched = true;
    visibleCount = PAGE_STEP;
    searchPage.urlMode = isHttpUrl(q);
    try {
      if (searchPage.urlMode) {
        searchPage.results = await invoke<SearchResultItem[]>("parse_online_url", { url: q });
        if (searchPage.results.length > 0) {
          const platform = searchPage.results[0].platform;
          if (platforms.some((item) => item.id === platform)) {
            searchPage.activePlatform = platform;
          }
        }
      } else {
        if (!searchPage.activePlatform) {
          await loadPlatforms();
        }
        if (!searchPage.activePlatform) {
          throw new Error("在线平台未配置，请先在设置中安装并启用插件");
        }
        searchPage.results = await invoke<SearchResultItem[]>("search_online", {
          query: q,
          platform: searchPage.activePlatform,
          limit: 100,
        });
      }
      if (searchPage.results.length === 0) {
        searchPage.error = searchPage.urlMode
          ? "无法识别该链接，或它不是受支持的歌曲/歌单"
          : "无结果";
      }
    } catch (e) {
      searchPage.error = String(e);
      searchPage.results = [];
    } finally {
      searchPage.loading = false;
    }
  }

  function selectPlatform(id: string) {
    searchPage.activePlatform = id;
    void saveClientState("search.platform", id);
    if (searchPage.searched && !searchPage.urlMode) doSearch();
  }

  async function playResult(item: SearchResultItem) {
    // A song URL plays just that song. A playlist URL queues the whole parsed
    // playlist. A normal keyword search result is a single-song queue.
    const queue = searchPage.urlMode ? searchPage.results : [item];
    const index = Math.max(
      0,
      queue.findIndex(
        (entry) => entry.platform === item.platform && entry.source_id === item.source_id,
      ),
    );
    try {
      const clientPlayback = !isTauri || (isRemoteMode() && getPlaybackTarget() === "client");
      if (clientPlayback) {
        const songs: Song[] = [];
        for (const entry of queue) {
          songs.push(
            await invoke<Song>("resolve_song", {
              platform: entry.platform,
              sourceId: entry.source_id,
            }),
          );
        }
        await player.playFromList(
          songs.map((song) => ({
            id: song.id,
            title: song.title,
            artist: song.artist,
            album: song.album,
          })),
          songs[index].id,
        );
      } else {
        const status = await invoke<PlaybackStatus>("play_online_results", {
          results: queue,
          index,
        });
        player.mediaId = status.media_id ?? null;
        player.title = item.title;
        player.artist = item.artist || "Unknown";
        player.album = item.album || "";
        player.cover = item.cover_url ?? null;
        player.isPlaying = true;
      }
      playingKey = item.platform + ":" + item.source_id;
    } catch (e) {
      console.error("play error:", e);
      actionError = "播放失败：" + String(e);
    }
  }

  async function editTags(item: SearchResultItem) {
    try {
      const song = await invoke<Song>("resolve_song", {
        platform: item.platform,
        sourceId: item.source_id,
      });
      editingSong = song;
      editingItemKey = keyOf(item);
      tagsByKey = { ...tagsByKey, [keyOf(item)]: song.tags };
    } catch (e) {
      actionError = "读取歌曲信息失败：" + String(e);
    }
  }

  async function closeTagEditor() {
    editingSong = null;
    const key = editingItemKey;
    editingItemKey = null;
    if (!key) return;
    const item = searchPage.results.find((entry) => keyOf(entry) === key);
    if (!item) return;
    try {
      const song = await invoke<Song>("resolve_song", {
        platform: item.platform,
        sourceId: item.source_id,
      });
      tagsByKey = { ...tagsByKey, [key]: song.tags };
    } catch {
      /* keep previous tags */
    }
  }

  async function openDownload(item: SearchResultItem) {
    try {
      const song = await invoke<Song>("resolve_song", {
        platform: item.platform,
        sourceId: item.source_id,
      });
      if (!isTauri) {
        const target = remoteDownloadTarget(song.id);
        if (!target) throw new Error("download endpoint unavailable");
        const link = document.createElement("a");
        link.href = target.url;
        link.download = "";
        link.click();
        return;
      }
      const suggested = song.title.replace(/[\\/:*?"<>|]/g, "_") + ".mp3";
      const path = await save({ defaultPath: suggested });
      if (!path) return;
      if (isRemoteMode()) {
        const target = remoteDownloadTarget(song.id);
        if (!target) throw new Error("download endpoint unavailable");
        await invoke("download_remote_to_path", { url: target.url, headers: target.headers, path });
      } else {
        await invoke("download_song_to_path", { id: song.id, path });
      }
    } catch (e) {
      actionError = "下载失败：" + String(e);
    }
  }

  function detailUrl(item: SearchResultItem): string | null {
    const id = item.source_id;
    switch (item.platform) {
      case "youtube":
        return "https://www.youtube.com/watch?v=" + id;
      case "bilibili":
        return "https://www.bilibili.com/video/" + id;
      case "soundcloud":
        return id;
      case "netease":
        return "https://music.163.com/#/song?id=" + id;
      case "kugou":
        return "https://www.kugou.com/song/#hash=" + id;
      case "kuwo":
        return "https://www.kuwo.cn/play_detail/" + id;
      case "tencent":
        return "https://y.qq.com/n/ryqq/songDetail/" + id;
      default:
        return null;
    }
  }

  async function showDetails(item: SearchResultItem) {
    const url = detailUrl(item);
    if (!url) {
      actionError = "该平台没有可打开的详情页";
      return;
    }
    try {
      await openUrl(url);
    } catch (e) {
      actionError = "无法打开浏览器：" + String(e);
    }
  }

  /** Platform-specific referer for covers that reject hotlinking. */
  function coverReferer(item: SearchResultItem): string | null {
    return item.platform === "bilibili" ? "https://www.bilibili.com/" : null;
  }

  /**
   * Cover URL to try first. On the web the server proxy URL is known
   * synchronously, so bilibili covers skip the failing direct request.
   */
  function coverSrc(item: SearchResultItem): string {
    if (!item.cover_url) return "";
    // Use the proxy whenever one is available (web / remote clients): it
    // applies the platform Referer and caches the bytes, which is what makes
    // hotlink-protected covers load at all.
    return remoteImageUrl(item.cover_url, coverReferer(item) ?? undefined) ?? item.cover_url;
  }

  async function proxyCoverImage(img: HTMLImageElement, item: SearchResultItem) {
    const url = item.cover_url;
    if (!url) {
      img.style.display = "none";
      return;
    }
    // Reused rows keep dataset entries: tie the failure mark to the URL.
    if (img.dataset.failedUrl === url) {
      img.style.display = "none";
      return;
    }
    img.style.display = "";
    try {
      const proxied = await invoke<string>("fetch_remote_image", {
        url,
        referer: coverReferer(item),
      });
      if (!proxied || proxied === img.src) throw new Error("proxy unavailable");
      img.dataset.failedUrl = "";
      img.src = proxied;
    } catch {
      img.dataset.failedUrl = url;
      img.style.display = "none";
    }
  }

  function proxyCover(event: Event, item: SearchResultItem) {
    void proxyCoverImage(event.currentTarget as HTMLImageElement, item);
  }

  function openMenu(event: MouseEvent, item: SearchResultItem) {
    event.preventDefault();
    event.stopPropagation();
    menu = { x: event.clientX, y: event.clientY, item };
  }

  function menuItems(item: SearchResultItem): MenuItem[] {
    if (selection.size > 1 && selection.has(item)) {
      return [
        { label: "下载 " + selection.size + " 首", icon: Download, action: () => void bulkSearchDownload() },
        { label: "编辑标签", icon: TagIcon, action: () => void bulkSearchTag() },
        { label: "取消多选", icon: X, action: clearSearchSelection },
      ];
    }
    return [
      { label: "播放", icon: Play, action: () => playResult(item) },
      { label: "编辑标签", icon: TagIcon, action: () => editTags(item) },
      { label: "详情", icon: Info, action: () => showDetails(item) },
      { label: "下载", icon: Download, action: () => openDownload(item) },
    ];
  }

  let sheetMenuItems = $derived(sheetItem ? menuItems(sheetItem) : []);

  function useHistory(value: string) {
    searchPage.query = value;
    doSearch();
  }

  function removeHistory(value: string) {
    searchStore.remove(value);
  }

  function keydown(e: KeyboardEvent) {
    if (e.key === "Enter") doSearch();
  }

  $effect(() => {
    const q = $page.url.searchParams.get("q");
    if (q !== null && q !== searchPage.query) {
      searchPage.query = q;
    }
  });
</script>

<div
  class="search-view"
  class:mobile={platform.mobileUI}
  bind:this={viewEl}
  onscroll={onViewScroll}
>
  <div class="source-tabs">
    {#each platforms as p}
      <button
        class="tab"
        class:active={searchPage.activePlatform === p.id}
        onclick={() => selectPlatform(p.id)}
      >
        {p.label}
      </button>
    {/each}
  </div>

  {#if actionError}
    <div class="action-error">{actionError}</div>
  {/if}

  {#if !searchPage.searched}
    <div class="history-section">
      <div class="history-title">
        <History size={14} />
        <span>Search History</span>
        {#if searchStore.history.length > 0}
          <button class="clear-all" onclick={() => (clearHistoryOpen = true)}>清除</button>
        {/if}
      </div>
      <div class="chips">
        {#each searchStore.history as h}
          <span class="chip-group">
            <button class="chip" onclick={() => useHistory(h)}>{h}</button>
            <button class="chip-remove" onclick={() => removeHistory(h)} title="移除">
              <X size={10} />
            </button>
          </span>
        {/each}
      </div>
    </div>
  {:else if searchPage.loading}
    <div class="state"><Loader size={24} class="spin" /> <p>搜索中...</p></div>
  {:else if searchPage.error}
    <div class="state">
      <Search size={28} class="empty-icon" />
      <p>{searchPage.error}</p>
    </div>
  {:else if searchPage.results.length > 0}
    {#if platform.mobileUI}
      <div class="mobile-results">
        <div class="search-bar">
          {#if selection.size > 0}
            <button class="bar-btn" onclick={clearSearchSelection}>取消</button>
            <span class="bar-title">已选 {selection.size} 首</span>
            <button class="bar-btn" onclick={() => selection.selectAll(visibleResults)}>全选</button>
            <button class="bar-btn" onclick={openBulkSheet}>操作</button>
          {:else}
            <span class="bar-title">
              {visibleResults.length} / {searchPage.results.length} 首
            </span>
            <button class="bar-btn" onclick={() => void doSearch()}>刷新</button>
          {/if}
        </div>

        <MobileSearchList
          results={visibleResults}
          {playingKey}
          {selection}
          {tagsByKey}
          {platformLabel}
          {coverSrc}
          onpress={onSearchPress}
          onmenu={openSheet}
          onlongpress={onSearchLongPress}
          oncovererror={(item, img) => void proxyCoverImage(img, item)}
          onreachbottom={autoLoadMore}
        />
      </div>
    {:else}
      <div class="results" bind:this={resultsEl}>
        <div class="table-header" oncontextmenu={openColumnMenu}>
          {#each columns as column (column.id)}
            <div
              class="th"
              style={columnStyle(column.id)}
              draggable="true"
              ondragstart={(e) => startColumnDrag(e, column.id)}
              ondragover={(e) => dragColumnOver(e, column.id)}
              ondragleave={dragColumnLeave}
              ondrop={(e) => dropColumn(e, column.id)}
              ondragend={endColumnDrag}
              title="拖动调序，右键显示/隐藏列"
            >
              <span class="th-label">{column.id === "index" ? "#" : column.label}</span>
              {#if !column.fixed}
                <div class="resize-handle" onpointerdown={(e) => startColumnResize(e, column)} title="拖动调宽"></div>
              {/if}
            </div>
          {/each}
          <div class="col-filler"></div>
        </div>
        {#each visibleResults as item, i}
          <div
            class="song-row"
            class:playing={playingKey === item.platform + ":" + item.source_id}
            role="button"
            tabindex="0"
            onclick={(e) => onSearchRowClick(item, i, e)}
            onkeydown={(e) => { if (e.key === "Enter") playResult(item); }}
            oncontextmenu={(e) => onSearchRowContext(item, i, e)}
          >
            {#each columns as column (column.id)}
              <div class="td" style={columnStyle(column.id)}>
                {#if column.id === "index"}
                  {#if selection.size > 0}
                    <span class="row-check-wrap">
                      <input
                        type="checkbox"
                        class="row-check"
                        checked={selection.has(item)}
                        onclick={(e) => e.stopPropagation()}
                        onchange={(e) => selection.setChecked(item, e.currentTarget.checked, i)}
                      />
                    </span>
                  {:else if item.cover_url}
                    <img class="row-cover" src={coverSrc(item)} alt="" loading="lazy" decoding="async" referrerpolicy="no-referrer" onerror={(e) => void proxyCover(e, item)} />
                  {:else}
                    <span class="cell-num">{i + 1}</span>
                  {/if}
                {:else if column.id === "title"}
                  <div class="name-cell">
                    <span class="name-text">{item.title}</span>
                    <span class="tag-badge">{platformLabel(item.platform)}</span>
                  </div>
                {:else if column.id === "tag"}
                  <div class="tag-cell">
                    {#each tagsByKey[keyOf(item)] ?? [] as tag}
                      <span class="tag-pill">{tag.namespace}:{tag.value}</span>
                    {/each}
                  </div>
                {:else if column.id === "artist"}
                  <span class="cell-text">{item.artist || ""}</span>
                {:else if column.id === "album"}
                  <span class="cell-text">{item.album || ""}</span>
                {:else if column.id === "duration"}
                  <span class="cell-time">{item.duration ? formatDuration(item.duration) : ""}</span>
                {/if}
              </div>
            {/each}
            <div class="col-filler"></div>
          </div>
        {/each}
      </div>
    {/if}
  {:else}
    <div class="state">
      <Search size={28} class="empty-icon" />
      <p>输入关键词或粘贴歌曲/歌单链接</p>
    </div>
  {/if}
</div>

{#if menu}
  <ContextMenu items={menuItems(menu.item)} x={menu.x} y={menu.y} onclose={() => (menu = null)} />
{/if}
<ConfirmDialog
  bind:open={clearHistoryOpen}
  title="清空搜索历史？"
  message="将删除全部搜索历史记录。"
  confirmLabel="清空"
  onconfirm={() => void searchStore.clear()}
/>
{#if columnMenu}
  <ContextMenu items={columnMenuItems} x={columnMenu.x} y={columnMenu.y} onclose={() => (columnMenu = null)} />
{/if}
{#if sheetOpen && sheetItem && sheetMenuItems.length > 0}
  <MenuSheet bind:open={sheetOpen} title={sheetItem.title} items={sheetMenuItems} />
{/if}
{#if editingSong}
  <TagEditor song={editingSong} onclose={() => void closeTagEditor()} />
{/if}
{#if bulkTagSongs}
  <MultiTagEditor
    songs={bulkTagSongs}
    onclose={() => {
      bulkTagSongs = null;
      clearSearchSelection();
    }}
    onsaved={(updated) => {
      const next = { ...tagsByKey };
      for (const song of updated) {
        const source = song.sources[0];
        if (source) next[source.platform + ":" + source.id] = song.tags;
      }
      tagsByKey = next;
      bulkTagSongs = null;
      clearSearchSelection();
    }}
  />
{/if}

<style>
  .search-view {
    display: flex;
    flex-direction: column;
    height: 100%;
    padding: 14px 24px;
    overflow-y: auto;
    user-select: none;
    gap: 10px;
  }

  /* Phone: no padding; the result list scrolls itself, while history/error
     states still scroll the page when they are taller than the viewport. */
  .search-view.mobile {
    padding: 0;
    gap: 0;
    overflow-x: hidden;
    overflow-y: auto;
  }

  .search-view.mobile .source-tabs {
    padding: 8px 10px 6px;
    overflow-x: auto;
    flex-wrap: nowrap;
    scrollbar-width: none;
  }

  /* Keep each platform tab on one line; the row scrolls instead of shrinking. */
  .search-view.mobile .tab {
    flex: none;
    white-space: nowrap;
  }
  .search-view.mobile .source-tabs::-webkit-scrollbar {
    display: none;
  }

  .search-view.mobile .history-section,
  .search-view.mobile .state,
  .search-view.mobile .action-error {
    margin: 0 12px;
  }

  .mobile-results {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  .search-bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 6px;
    height: 40px;
    padding: 0 6px 0 12px;
    border-bottom: 1px solid var(--panel-border);
  }

  .bar-title {
    flex: 1;
    min-width: 0;
    font-size: 12px;
    color: color-mix(in oklch, var(--color-base-content) 60%, transparent);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .bar-btn {
    flex: none;
    height: 30px;
    padding: 0 10px;
    border: 1px solid var(--panel-border);
    border-radius: 7px;
    background: var(--color-base-200);
    color: color-mix(in oklch, var(--color-base-content) 85%, transparent);
    font-size: 12px;
    cursor: pointer;
  }

  .bar-btn:active {
    border-color: var(--color-primary);
    color: var(--color-primary);
  }

  .source-tabs {
    display: flex;
    gap: 2px;
    flex-shrink: 0;
  }

  .tab {
    padding: 6px 10px;
    font-size: 13px;
    color: color-mix(in oklch, var(--color-base-content) 65%, transparent);
    background: none;
    border: none;
    border-bottom: 2px solid transparent;
  }

  .tab:hover {
    color: var(--color-base-content);
  }

  .tab.active {
    color: var(--color-base-content);
    border-bottom-color: var(--color-base-content);
  }

  .action-error {
    padding: 6px 10px;
    border-radius: 6px;
    background: color-mix(in oklch, var(--color-error) 10%, transparent);
    border: 1px solid color-mix(in oklch, var(--color-error) 25%, transparent);
    color: var(--color-error);
    font-size: 11px;
  }

  .history-section {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .history-title {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 14px;
    font-weight: 600;
    color: var(--color-base-content);
  }

  .clear-all {
    margin-left: auto;
    font-size: 11px;
    color: color-mix(in oklch, var(--color-base-content) 50%, transparent);
    background: none;
    border: none;
  }

  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }

  .chip-group {
    display: inline-flex;
    align-items: center;
    background: var(--color-base-200);
    border: 1px solid var(--color-base-300);
    border-radius: 6px;
    overflow: hidden;
  }

  .chip {
    padding: 7px 12px;
    font-size: 12.5px;
    color: color-mix(in oklch, var(--color-base-content) 90%, transparent);
    background: none;
    border: none;
    max-width: 180px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .chip:hover {
    background: var(--color-base-300);
  }

  .chip-remove {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    color: color-mix(in oklch, var(--color-base-content) 50%, transparent);
    background: none;
    border: none;
  }

  .chip-remove:hover {
    color: var(--color-base-content);
  }

  .results {
    display: flex;
    flex-direction: column;
  }

  .results {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  .res-col {
    position: relative;
    display: flex;
    align-items: center;
    font-size: 11px;
    color: color-mix(in oklch, var(--color-base-content) 50%, transparent);
    overflow: hidden;
  }

  .col-resize {
    position: absolute;
    top: 0;
    right: -3px;
    width: 6px;
    height: 100%;
    cursor: col-resize;
    z-index: 2;
  }

  .column-btn {
    margin-left: auto;
    border: 1px solid var(--panel-border);
    border-radius: 4px;
    background: var(--color-base-200);
    color: color-mix(in oklch, var(--color-base-content) 60%, transparent);
    font-size: 12px;
    padding: 0 6px;
    cursor: pointer;
  }

  .res-source {
    font-size: 12px;
    color: var(--color-primary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .table-header {
    display: flex;
    align-items: stretch;
    height: 32px;
    min-width: 0;
    overflow: hidden;
    background: var(--color-base-200);
    border-bottom: 1px solid var(--color-base-300);
    font-size: 11px;
    font-weight: 600;
    color: color-mix(in oklch, var(--color-base-content) 70%, transparent);
    text-transform: uppercase;
    letter-spacing: 0.5px;
    user-select: none;
  }
  .th { position: relative; display: flex; align-items: center; padding: 0 8px; min-width: 0; border-right: 1px solid var(--panel-border); cursor: grab; }
  .th:active { cursor: grabbing; }
  .th.drop-target::after { content: ""; position: absolute; right: -1px; top: 4px; bottom: 4px; width: 2px; background: var(--color-primary); border-radius: 1px; }
  .th-label { flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .resize-handle { position: absolute; right: 0; top: 0; bottom: 0; width: 7px; cursor: col-resize; z-index: 3; touch-action: none; }
  .resize-handle::after { content: ""; position: absolute; left: 50%; top: 6px; bottom: 6px; width: 1px; background: transparent; }
  .resize-handle:hover::after { background: color-mix(in oklch, var(--color-primary) 60%, transparent); }
  .col-filler { flex: 1 1 0; min-width: 0; }
  .song-row { display: flex; align-items: center; height: 36px; min-height: 36px; min-width: 0; color: var(--color-base-content); font-size: 13px; cursor: pointer; transition: background .1s; border-radius: 0; }
  .song-row:hover { background: color-mix(in oklch, var(--color-base-300) 70%, transparent); }
  .song-row.playing { background: color-mix(in oklch, var(--color-primary) 12%, transparent); }
  .song-row.playing .name-text { color: var(--color-primary); }
  .td { display: flex; align-items: center; padding: 0 8px; min-width: 0; min-height: 30px; user-select: text; overflow: hidden; }
  .cell-num { color: color-mix(in oklch, var(--color-base-content) 50%, transparent); font-size: 12px; }
  .row-check-wrap { display: flex; align-items: center; justify-content: center; width: 100%; height: 30px; }
  .row-check { width: 16px; height: 16px; accent-color: var(--color-primary); cursor: pointer; }
  .row-cover { display: block; width: 30px; height: 30px; border-radius: 3px; object-fit: cover; }
  .name-cell { display: flex; align-items: center; gap: 6px; min-width: 0; width: 100%; }
  .name-text { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .tag-badge { flex: none; font-size: 10px; padding: 1px 5px; border-radius: 4px; background: color-mix(in oklch, var(--color-primary) 15%, transparent); color: var(--color-primary); }
  .tag-cell { width: 100%; min-width: 0; display: flex; align-items: center; gap: 3px; overflow: hidden; white-space: nowrap; }
  .tag-pill { flex: none; max-width: 180px; overflow: hidden; text-overflow: ellipsis; font-size: 10px; line-height: 1.5; padding: 1px 5px; border-radius: 999px; background: var(--color-base-300); color: color-mix(in oklch, var(--color-base-content) 70%, transparent); }
  .cell-text { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .cell-time { color: color-mix(in oklch, var(--color-base-content) 60%, transparent); font-size: 12px; }
  .column-btn { border: 1px solid var(--panel-border); border-radius: 4px; background: var(--color-base-200); color: color-mix(in oklch, var(--color-base-content) 60%, transparent); font-size: 12px; padding: 0 6px; margin: 4px; cursor: pointer; }

  .result-header {
    display: flex;
    align-items: center;
    height: 28px;
    padding: 0 8px;
    border-bottom: 1px solid var(--color-base-300);
    color: color-mix(in oklch, var(--color-base-content) 50%, transparent);
    font-size: 11px;
  }

  .result-row {
    display: flex;
    align-items: center;
    height: 40px;
    padding: 0 8px;
    cursor: pointer;
    border-radius: 4px;
    transition: background 0.1s;
  }

  .result-row:hover {
    background: color-mix(in oklch, var(--color-base-300) 70%, transparent);
  }

  .result-row.playing {
    background: color-mix(in oklch, var(--color-primary) 12%, transparent);
  }

  .result-row.playing .res-title {
    color: var(--color-primary);
  }

  .res-index {
    width: 34px;
    color: color-mix(in oklch, var(--color-base-content) 50%, transparent);
    font-size: 12px;
    text-align: center;
    flex: none;
  }

  .row-check { width: 16px; height: 16px; accent-color: var(--color-primary); cursor: pointer; }

  .res-cover {
    display: block;
    width: 30px;
    height: 30px;
    border-radius: 4px;
    object-fit: cover;
  }

  .res-main {
    flex: 2;
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }

  .res-title {
    font-size: 13px;
    color: var(--color-base-content);
  }

  .res-platform {
    flex: none;
    font-size: 10px;
    padding: 1px 5px;
    border-radius: 4px;
    background: color-mix(in oklch, var(--color-primary) 15%, transparent);
    color: var(--color-primary);
  }

  .res-artist {
    flex: 1.5;
    font-size: 13px;
    color: color-mix(in oklch, var(--color-base-content) 70%, transparent);
  }

  .res-album {
    flex: 1.5;
    font-size: 13px;
    color: color-mix(in oklch, var(--color-base-content) 60%, transparent);
  }

  .res-duration {
    width: 70px;
    text-align: right;
    font-size: 12px;
    color: color-mix(in oklch, var(--color-base-content) 60%, transparent);
  }

  .res-action {
    width: 30px;
  }

  .row-btn {
    display: flex;
    align-items: center;
    justify-content: center;
    width: 30px;
    height: 30px;
    border-radius: 5px;
    background: none;
    border: none;
    color: color-mix(in oklch, var(--color-base-content) 60%, transparent);
  }

  .row-btn:hover {
    background: var(--color-base-300);
    color: var(--color-base-content);
  }

  .state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 10px;
    color: color-mix(in oklch, var(--color-base-content) 55%, transparent);
  }

  .empty-icon {
    opacity: 0.4;
  }

  .spin {
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  .download-backdrop {
    position: fixed; inset: 0; z-index: 700;
    background: rgba(0, 0, 0, 0.45);
    display: flex; align-items: center; justify-content: center;
  }
  .download-dialog {
    width: min(520px, calc(100vw - 40px));
    background: var(--color-base-200);
    border: 1px solid var(--panel-border-strong);
    border-radius: 10px;
    padding: 16px;
    display: flex; flex-direction: column; gap: 8px;
    box-shadow: var(--shadow-lg);
  }
  .download-dialog h3 { margin: 0; font-size: 14px; }
  .download-title { margin: 0; font-size: 12px; color: color-mix(in oklch, var(--color-base-content) 70%, transparent); }
  .download-label { font-size: 11px; color: color-mix(in oklch, var(--color-base-content) 60%, transparent); }
  .download-input {
    width: 100%; box-sizing: border-box;
    padding: 6px 9px;
    border: 1px solid var(--color-base-300);
    border-radius: 5px;
    background: var(--color-base-100);
    color: var(--color-base-content);
    font: 11px var(--font-mono, monospace);
  }
  .download-input:focus { outline: none; border-color: var(--color-primary); }
  .download-success {
    margin: 2px 0; font-size: 11px; color: var(--color-success);
    overflow-wrap: anywhere; user-select: text;
  }
  .download-actions { display: flex; justify-content: flex-end; gap: 6px; margin-top: 4px; }
  .download-actions button {
    padding: 5px 10px; border-radius: 5px; border: 1px solid var(--panel-border);
    background: var(--color-base-100); color: color-mix(in oklch, var(--color-base-content) 80%, transparent);
    font-size: 12px;
  }
  .download-actions button:hover:not(:disabled) { border-color: var(--color-primary); color: var(--color-primary); }
  .download-actions button:disabled { opacity: 0.5; }
</style>
