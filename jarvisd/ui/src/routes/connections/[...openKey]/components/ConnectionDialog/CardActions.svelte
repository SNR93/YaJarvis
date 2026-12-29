<script>
  import { onDestroy } from "svelte";
  import { api } from "#helpers/core.js";

  let { id, actions, dynamic = false, settings, allowedIds = null, onDone = null } = $props();
  let panel = $state(null);
  let visible = $derived((dynamic ? actions.filter(a => panel?.visible?.includes(a.id)) : actions)
    .filter((action) => !allowedIds || allowedIds.includes(action.id)));
  let revision = 0;
  let loading = false;
  async function refresh() {
    if (!dynamic || busy || loading || document.hidden) return;
    const current = revision;
    loading = true;
    try {
      const next = await api("POST", `/api/plugins/${encodeURIComponent(id)}/actions/panel-state`, {}, { signal: lifetime.signal });
      if (current !== revision) return;
      panel = next;
      if (!next.visible?.includes(active)) { prompt = null; value = ""; }
    } catch (e) {
      if (current === revision) panel = { message: e.message };
    } finally { loading = false; }
  }
  let active = $state("");
  let prompt = $state(null);
  let value = $state("");
  let message = $state("");
  let busy = $state(false);
  let job = $state(null);
  let jobTimer = 0;
  const lifetime = new AbortController();
  onDestroy(() => { lifetime.abort(); clearTimeout(jobTimer); });
  $effect(() => {
    if (!dynamic) return;
    void settings;
    queueMicrotask(refresh);
    const timer = setInterval(refresh, 5000);
    return () => clearInterval(timer);
  });

  async function send(action, step = "", input = "") {
    if (busy || job) return;
    if (!step) {
      active = action;
      prompt = null;
    }
    busy = true;
    revision++;
    value = "";
    message = "";
    try {
      const result = await api("POST",
        `/api/plugins/${encodeURIComponent(id)}/actions/${encodeURIComponent(action)}`,
        { step, value: input }, { signal: lifetime.signal });
      prompt = result.prompt ?? null;
      message = result.message || "";
      if (result.job) {
        job = result.job;
        void pollJob(action, result.job.id);
        return;
      }
      value = prompt?.options?.[0]?.value ?? "";
      if (!prompt) await onDone?.();
    } catch (e) {
      if (!lifetime.signal.aborted) {
        message = e.message;
        if (prompt?.type === "select") value = input;
      }
    } finally {
      busy = false;
      if (!prompt) await refresh();
    }
  }

  async function pollJob(action, jobId) {
    clearTimeout(jobTimer);
    if (!job || job.id !== jobId || lifetime.signal.aborted) return;
    try {
      const result = await api("POST",
        `/api/plugins/${encodeURIComponent(id)}/actions/${encodeURIComponent(action)}`,
        { step: "job-status", value: jobId }, { signal: lifetime.signal });
      if (!job || job.id !== jobId) return;
      if (result.job) job = result.job;
      if (["done", "error", "cancelled"].includes(job?.status)) {
        const succeeded = job.status === "done";
        message = result.message || job.message || (job.status === "done" ? "Готово" : "Задача остановлена");
        job = null;
        await refresh();
        if (succeeded) await onDone?.();
        return;
      }
    } catch (e) {
      if (!lifetime.signal.aborted && job?.id === jobId) {
        message = e.message;
        job = null;
      }
      return;
    }
    jobTimer = setTimeout(() => pollJob(action, jobId), 1500);
  }

  async function cancelJob() {
    if (!job?.cancellable || busy) return;
    const current = job;
    busy = true;
    try {
      const result = await api("POST",
        `/api/plugins/${encodeURIComponent(id)}/actions/${encodeURIComponent(active)}`,
        { step: "job-cancel", value: current.id }, { signal: lifetime.signal });
      if (result.job) job = result.job;
      if (job && ["done", "error", "cancelled"].includes(job.status)) {
        const succeeded = job.status === "done";
        const finalMessage = result.message || job.message || (succeeded ? "Готово" : "Задача остановлена");
        clearTimeout(jobTimer);
        job = null;
        message = finalMessage;
        if (succeeded) await onDone?.();
        return;
      }
      message = result.message || "Отмена запрошена";
    } catch (e) { message = e.message; }
    finally { busy = false; }
  }
</script>

<div class="cn-body plg-form" aria-busy={busy}>
  {#if dynamic}<p class="note" role="status">{panel?.message || "Проверяю состояние…"}</p>{/if}
  <div class="row">
    {#each visible as action (action.id)}
      <button class="btn sm" type="button" disabled={busy || !!job} onclick={() => send(action.id)}>{action.label}</button>
    {/each}
  </div>
  {#if message || busy}
    <p class="note" role="status">{busy ? "Подождите…" : message}</p>
  {/if}
  {#if job}
    <div class="note" role="status" aria-live="polite">
      <p>{job.message || (job.status === "queued" ? "В очереди…" : "Выполняется…")}</p>
      {#if job.progress != null}<progress max="100" value={job.progress}></progress>{/if}
      {#if job.cancellable}<button class="btn sm ghost" type="button" disabled={busy} onclick={cancelJob}>Отменить</button>{/if}
    </div>
  {/if}
  {#if prompt}
    <form class="f" onsubmit={(e) => { e.preventDefault(); send(active, prompt.step, value); }}>
      <label for={"pl-action-" + id}>{prompt.label}</label>
      {#if prompt.type === "select"}
        <select id={"pl-action-" + id} bind:value disabled={busy}>
          {#each prompt.options as option (option.value)}
            <option value={option.value}>{option.label}</option>
          {/each}
        </select>
      {:else}
        <input id={"pl-action-" + id} type={prompt.type} bind:value disabled={busy} autocomplete="off" maxlength="1024" required>
      {/if}
      <button class="btn sm primary" type="submit" disabled={busy || !value}>Продолжить</button>
    </form>
  {/if}
</div>
