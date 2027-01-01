<script lang="ts">
  import type { PendingPermissionRequest, PermissionOption } from '../types/acp';
  import { Badge } from '$lib/components/ui/badge';
  import { Button } from '$lib/components/ui/button';
  import { ShieldAlert } from '@lucide/svelte';

  let {
    request,
    onRespond
  }: {
    request: PendingPermissionRequest;
    onRespond: (requestId: string, optionId?: string) => void;
  } = $props();

  const OPTION_ORDER: Record<string, number> = {
    allow_once: 0,
    allow_always: 1,
    reject_once: 2,
    reject_always: 3
  };

  let hasArgs = $derived(request.toolArguments && Object.keys(request.toolArguments).length > 0);

  let orderedOptions = $derived.by(() => {
    return [...request.options].sort((a, b) => {
      const aKey = a.kind || a.optionId;
      const bKey = b.kind || b.optionId;
      const aRank = OPTION_ORDER[aKey] ?? 99;
      const bRank = OPTION_ORDER[bKey] ?? 99;
      return aRank - bRank;
    });
  });

  function formatOptionLabel(opt: PermissionOption): string {
    const key = opt.kind || opt.optionId;
    if (key === 'allow_once') return 'Allow Once';
    if (key === 'allow_always') return 'Allow Always';
    if (key === 'reject_once') return 'Reject';
    if (key === 'reject_always') return 'Reject Always';
    return opt.name
      .replace(/[_-]+/g, ' ')
      .replace(/\b\w/g, (ch) => ch.toUpperCase());
  }

  function getOptionVariant(opt: PermissionOption): 'default' | 'secondary' | 'outline' | 'ghost' {
    const key = opt.kind || opt.optionId;
    if (key === 'allow_once') return 'default';
    if (key === 'allow_always') return 'secondary';
    if (key === 'reject_once') return 'outline';
    if (key === 'reject_always') return 'ghost';
    return 'outline';
  }
</script>

<div class="rounded-xl border border-foreground/25 bg-card p-3.5 shadow-sm flex flex-col gap-3">
  <div class="flex items-center justify-between gap-2 flex-wrap">
    <div class="flex items-center gap-2 min-w-0">
      <ShieldAlert class="size-4 text-foreground shrink-0" />
      <span class="text-xs font-semibold text-foreground">Tool Permission Required</span>
    </div>
    <Badge variant="secondary" class="font-mono text-[10px]">{request.toolName}</Badge>
  </div>

  {#if hasArgs}
    <pre class="select-text bg-muted/50 border border-border rounded-md p-2 overflow-x-auto text-[11px] font-mono leading-relaxed max-h-40"><code>{JSON.stringify(request.toolArguments, null, 2)}</code></pre>
  {/if}

  <div class="flex flex-wrap items-center gap-2">
    {#each orderedOptions as opt (opt.optionId)}
      <Button
        variant={getOptionVariant(opt)}
        size="sm"
        class="text-xs cursor-pointer"
        onclick={() => onRespond(request.requestId, opt.optionId)}
      >
        {formatOptionLabel(opt)}
      </Button>
    {/each}
  </div>
</div>
