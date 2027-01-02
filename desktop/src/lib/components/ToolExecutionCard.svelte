<script lang="ts">
  import type { ToolCall } from '../types/acp';
  import { ChevronDown, Loader2, Check, X, Circle } from '@lucide/svelte';

  let { toolCall }: { toolCall: ToolCall } = $props();
  let expanded = $state(false);
  let hasArgs = $derived(toolCall.arguments && Object.keys(toolCall.arguments).length > 0);
</script>

<div class="rounded-lg border border-border/80 bg-muted/25 overflow-hidden text-xs transition-colors">
  <button
    type="button"
    class="w-full flex items-center gap-2 px-2.5 py-1.5 hover:bg-muted/60 text-left transition-colors cursor-pointer min-h-7"
    onclick={() => expanded = !expanded}
  >
    <span class="flex items-center justify-center shrink-0">
      {#if toolCall.status === 'running'}
        <Loader2 class="size-3.5 text-muted-foreground animate-spin shrink-0" />
      {:else if toolCall.status === 'completed'}
        <Check class="size-3.5 text-foreground/75 shrink-0" />
      {:else if toolCall.status === 'failed'}
        <X class="size-3.5 text-destructive shrink-0" />
      {:else}
        <Circle class="size-3 text-muted-foreground/50 shrink-0" />
      {/if}
    </span>
    <span class="font-mono text-[11px] leading-tight text-foreground/85 flex-1 truncate">{toolCall.name}</span>
    <ChevronDown class="size-3.5 text-muted-foreground/60 shrink-0 transition-transform duration-150 {expanded ? 'rotate-180' : ''}" />
  </button>

  {#if expanded}
    <div class="px-3 py-2.5 bg-background/80 border-t border-border/60 flex flex-col gap-2.5">
      {#if hasArgs}
        <div class="flex flex-col gap-1">
          <span class="text-[9px] uppercase tracking-wider font-semibold text-muted-foreground/80 font-sans">Input Parameters</span>
          <pre class="select-text bg-muted/50 border border-border/50 rounded-md p-2 overflow-x-auto text-[11px] font-mono leading-relaxed max-h-48"><code>{JSON.stringify(toolCall.arguments, null, 2)}</code></pre>
        </div>
      {/if}

      {#if toolCall.result}
        <div class="flex flex-col gap-1">
          <span class="text-[9px] uppercase tracking-wider font-semibold text-muted-foreground/80 font-sans">Execution Result</span>
          <pre class="select-text bg-muted/50 border border-border/50 rounded-md p-2 overflow-x-auto text-[11px] font-mono leading-relaxed max-h-48"><code>{toolCall.result}</code></pre>
        </div>
      {/if}

      {#if toolCall.error}
        <div class="flex flex-col gap-1">
          <span class="text-[9px] uppercase tracking-wider font-semibold text-destructive/80 font-sans">Error Output</span>
          <pre class="select-text bg-destructive/5 border border-destructive/20 rounded-md p-2 overflow-x-auto text-[11px] font-mono leading-relaxed text-destructive max-h-48"><code>{toolCall.error}</code></pre>
        </div>
      {/if}
    </div>
  {/if}
</div>
