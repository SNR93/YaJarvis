<script>
  import { api, icon } from "#helpers/core.js";
  import CardActions from "../../connections/[...openKey]/components/ConnectionDialog/CardActions.svelte";

  let { id, pages = [], actions = [], dynamic = false } = $props();
  let selected = $state("");
  let view = $state(null);
  let error = $state("");
  let loading = $state(false);
  let requestNo = 0;
  let active = $derived(pages.find((page) => page.id === selected));
  let actionIds = $derived([...new Set((view?.blocks || []).filter((block) => block.type === "actions")
    .flatMap((block) => block.items || []).map((item) => item.action).filter(Boolean))]);

  async function load(pageId = selected) {
    if (!pageId) return;
    const mine = ++requestNo;
    loading = true;
    error = "";
    try {
      const result = await api("POST", `/api/plugins/${encodeURIComponent(id)}/page`, { page: pageId });
      if (mine === requestNo) view = result;
    } catch (e) { if (mine === requestNo) { error = e.message; view = null; } }
    finally { if (mine === requestNo) loading = false; }
  }

  $effect(() => {
    if (!selected && pages.length) selected = pages[0].id;
    if (selected) void load(selected);
  });
</script>

{#if pages.length}
  <section class="sec">
    <div class="sec-h"><h2>Страницы плагина</h2></div>
    <div class="sec-b">
      <div class="tabs" role="tablist" aria-label="Страницы плагина">
        {#each pages as page (page.id)}
          <button type="button" class:active={selected === page.id} role="tab" aria-selected={selected === page.id}
            onclick={() => { selected = page.id; }}>{#if page.icon}{@html icon(page.icon)} {/if}{page.title}</button>
        {/each}
      </div>
      {#if active?.group}<p class="muted">{active.group}</p>{/if}
      {#if loading}<p class="muted" role="status">Загружаю страницу…</p>
      {:else if error}<p class="err" role="alert">{error}</p>
      {:else if view}
        {#if view.title}<h3>{view.title}</h3>{/if}
        {#if view.subtitle}<p class="muted">{view.subtitle}</p>{/if}
        {#each view.blocks || [] as block, index (index)}
          {#if block.type === "text"}<p class:muted={block.muted}>{block.text}</p>
          {:else if block.type === "stat" || block.type === "status"}
            <div class="page-stat" class:bad={block.tone === "bad"} class:warn={block.tone === "warn"}>
              <b>{block.value}</b>{#if block.label}<span>{block.label}</span>{/if}{#if block.hint}<small>{block.hint}</small>{/if}
            </div>
          {:else if block.type === "list"}
            <div class="page-list">{#each block.items as item, i (i)}<div><span>{item.label}{#if item.hint}<small>{item.hint}</small>{/if}</span>{#if item.value}<b>{item.value}</b>{/if}</div>{/each}</div>
          {:else if block.type === "progress"}
            <label class="page-progress">{block.label}<progress value={block.value} max={block.max}></progress>{block.hint}</label>
          {:else if block.type === "table"}
            <div class="page-table"><table><thead><tr>{#each block.columns as col (col.key)}<th>{col.label}</th>{/each}</tr></thead>
              <tbody>{#each block.rows as row, i (i)}<tr>{#each block.columns as col (col.key)}<td>{row.cells.find((cell) => cell.key === col.key)?.value ?? ""}</td>{/each}</tr>{/each}</tbody></table></div>
            {#if block.empty && !block.rows.length}<p class="muted">{block.empty}</p>{/if}
          {:else if block.type === "chart"}
            {@const points = block.points || []}
            {@const maxValue = Math.max(1, ...points.map((point) => Number(point)))}
            <div class="page-chart" aria-label={block.label} role="img"><span>{block.label}</span><div>{#each points as point, i (i)}<i title={`${i + 1}: ${point}`} style={`height:${Math.max(3, Number(point) / maxValue * 100)}%`}></i>{/each}</div>{#if block.hint}<small>{block.hint}</small>{/if}</div>
          {/if}
        {/each}
        {#if actionIds.length}<CardActions {id} {actions} {dynamic} allowedIds={actionIds} onDone={() => load()} />{/if}
      {/if}
    </div>
  </section>
{/if}

<style>
  .tabs{display:flex;gap:6px;overflow:auto;margin-bottom:12px}.tabs button{border:1px solid var(--line);border-radius:8px;background:var(--raise);color:var(--fg);padding:8px 12px}.tabs button.active{border-color:var(--acc);color:var(--acc-ink)}
  .page-stat,.page-list>div,.page-progress,.page-chart{display:grid;gap:5px;padding:10px 12px;border:1px solid var(--soft-line);border-radius:10px;margin:8px 0}.page-stat{grid-template-columns:auto 1fr}.page-stat small{grid-column:1/-1;color:var(--fg2)}.page-stat.bad b{color:var(--bad)}.page-stat.warn b{color:var(--warn)}.page-list>div{display:flex;justify-content:space-between}.page-list small,.page-chart small{display:block;color:var(--fg2)}.page-table{overflow:auto}.page-table table{width:100%;border-collapse:collapse}.page-table th,.page-table td{text-align:left;padding:7px;border-bottom:1px solid var(--soft-line)}.page-chart>div{height:100px;display:flex;align-items:end;gap:3px}.page-chart i{flex:1;background:var(--acc);border-radius:3px 3px 0 0}.page-progress progress{width:100%}
</style>
