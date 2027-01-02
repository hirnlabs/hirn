<script lang="ts">
  import { parseUserMessageSegments } from '../utils/attachments';
  import * as Tooltip from '$lib/components/ui/tooltip';
  import { File, Folder } from '@lucide/svelte';

  let { content }: { content: string } = $props();

  let segments = $derived(parseUserMessageSegments(content));
</script>

<div class="text-sm text-foreground leading-relaxed whitespace-pre-wrap break-words select-text">
  {#each segments as seg}
    {#if seg.type === 'text'}
      {seg.text}
    {:else if seg.type === 'file'}
      <Tooltip.Root>
        <Tooltip.Trigger>
          {#snippet child({ props })}
            <span
              {...props}
              class="inline-flex items-center gap-1 align-baseline rounded-md bg-background/85 border border-border px-1.5 py-0.5 text-xs font-mono font-medium text-foreground mx-0.5 max-w-full cursor-default"
            >
              <File class="size-3 shrink-0 text-muted-foreground" />
              <span class="truncate max-w-[260px]">{seg.label}</span>
            </span>
          {/snippet}
        </Tooltip.Trigger>
        <Tooltip.Content sideOffset={4} class="font-mono text-[11px] max-w-md break-all">
          {seg.path}
        </Tooltip.Content>
      </Tooltip.Root>
    {:else if seg.type === 'folder'}
      <Tooltip.Root>
        <Tooltip.Trigger>
          {#snippet child({ props })}
            <span
              {...props}
              class="inline-flex items-center gap-1 align-baseline rounded-md bg-background/85 border border-border px-1.5 py-0.5 text-xs font-mono font-medium text-foreground mx-0.5 max-w-full cursor-default"
            >
              <Folder class="size-3 shrink-0 text-muted-foreground" />
              <span class="truncate max-w-[260px]">{seg.label}</span>
            </span>
          {/snippet}
        </Tooltip.Trigger>
        <Tooltip.Content sideOffset={4} class="font-mono text-[11px] max-w-md break-all">
          {seg.path}
        </Tooltip.Content>
      </Tooltip.Root>
    {:else if seg.type === 'command'}
      <span class="inline-flex items-center align-baseline rounded-md bg-primary/12 text-primary px-1.5 py-0.5 text-xs font-mono font-semibold mx-0.5">
        {seg.text}
      </span>
    {:else if seg.type === 'mention'}
      <span class="inline-flex items-center align-baseline rounded-md bg-background/85 border border-border px-1.5 py-0.5 text-xs font-mono font-medium text-foreground mx-0.5">
        {seg.text}
      </span>
    {/if}
  {/each}
</div>
