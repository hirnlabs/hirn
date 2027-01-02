<script lang="ts">
  import * as Kbd from './ui/kbd';
  import { keybindingStore } from '../stores/keybindings.svelte';
  import { onMount } from 'svelte';
  import type { SessionStore } from '../stores/session.svelte';
  import type {
    AcpModel,
    ChatMessage,
    ToolCall,
    AcpExtensionItem,
    ExplicitToolPermission,
    ParentPermissionState
  } from '../types/acp';
  import ToolExecutionCard from './ToolExecutionCard.svelte';
  import MarkdownContent from './MarkdownContent.svelte';
  import UserMessageContent from './UserMessageContent.svelte';
  import PermissionRequestCard from './PermissionRequestCard.svelte';
  import ErrorCard from './ErrorCard.svelte';
  import { resolveAttachmentPath } from '../utils/attachments';
  import * as InputGroup from './ui/input-group';
  import * as DropdownMenu from './ui/dropdown-menu';
  import * as Select from './ui/select';
  import { Separator } from './ui/separator';
  import { Input } from './ui/input';
  import { Badge } from './ui/badge';
  import { 
    ChevronDown, 
    Paperclip, 
    X, 
    Search, 
    Star, 
    Check, 
    Compass,
    Brain,
    Wrench,
    Sparkles,
    Play,
    Square,
    Plus as IconPlus,
    ArrowUp as ArrowUpIcon,
    CornerDownLeft,
    File,
    Folder,
    Mic,
    MicOff,
    Terminal,
    Globe,
    Code,
    Cpu,
    Layers,
    Bot,
    FileText,
    Info,
    RefreshCw,
    ThumbsUp,
    ThumbsDown,
    GitBranch,
    Repeat,
    SlidersHorizontal,
    Settings,
    ChevronRight,
    Zap,
    ShieldCheck,
    MessageSquare,
    Plug,
    Loader2,
    AlertCircle
  } from '@lucide/svelte';

  let { store }: { store: SessionStore } = $props();
  let promptText = $state('');

  const recentApps = [
    { name: 'Terminal', icon: Terminal, prompt: 'Run terminal command ' },
    { name: 'Web Search', icon: Globe, prompt: 'Search the web for ' },
    { name: 'Code Editor', icon: Code, prompt: 'Write a program to ' },
    { name: 'Python Exec', icon: Cpu, prompt: 'Analyze dataset with Python ' },
    { name: 'Linear Tasks', icon: Layers, prompt: 'Check my open Linear issues ' }
  ];

  // Slash commands / Skills & Tools grouped into sections
  const slashCommands = [
    {
      group: 'Skills',
      items: [
        { id: 'git_status', name: '/git_status', desc: 'Check git status and modified files', icon: Code },
        { id: 'code_review', name: '/code_review', desc: 'Run automated code review on branch changes', icon: Check },
        { id: 'diagnose', name: '/diagnose', desc: 'Debug issues and inspect system logs', icon: Wrench }
      ]
    },
    {
      group: 'Tools',
      items: [
        { id: 'run_command', name: '/run_command', desc: 'Execute bash/powershell shell command', icon: Terminal },
        { id: 'web_search', name: '/web_search', desc: 'Search the web for info & docs', icon: Globe },
        { id: 'read_file', name: '/read_file', desc: 'Read content from workspace file', icon: File },
        { id: 'linear', name: '/linear', desc: 'Search and sync Linear tasks', icon: Layers }
      ]
    }
  ];

  // Dummy local markdown & project files for @ mention
  const fileMentions = [
    { name: 'CONTEXT-MAP.md', path: 'CONTEXT-MAP.md', desc: 'Domain context map architecture', icon: FileText },
    { name: 'AGENTS.md', path: 'AGENTS.md', desc: 'Agent skills and triage label specs', icon: FileText },
    { name: 'README.md', path: 'README.md', desc: 'Project overview and setup guide', icon: FileText },
    { name: 'docs/domain.md', path: 'docs/domain.md', desc: 'Multi-context domain documentation', icon: FileText },
    { name: 'docs/issue-tracker.md', path: 'docs/issue-tracker.md', desc: 'Linear issue tracker integration', icon: FileText },
    { name: 'src/lib/stores/session.svelte.ts', path: 'src/lib/stores/session.svelte.ts', desc: 'Session state management store', icon: Code }
  ];

  // Autocomplete menu state
  let isSlashMenuOpen = $state(false);
  let isAtMenuOpen = $state(false);
  let menuSearchQuery = $state('');
  let menuSelectedIndex = $state(0);

  type SlashItem = typeof slashCommands[0]['items'][0];

  let groupedSlashCommands = $derived(() => {
    const q = menuSearchQuery.toLowerCase();
    const result: { group: string; items: SlashItem[] }[] = [];
    for (const cat of slashCommands) {
      const filtered = cat.items.filter(c => c.name.toLowerCase().includes(q) || c.desc.toLowerCase().includes(q));
      if (filtered.length > 0) {
        result.push({ group: cat.group, items: filtered });
      }
    }
    return result;
  });

  let flatSlashCommands = $derived(() => {
    return groupedSlashCommands().flatMap(g => g.items);
  });

  let filteredFileMentions = $derived(() => {
    const q = menuSearchQuery.toLowerCase();
    if (!q) return fileMentions;
    return fileMentions.filter(f => f.name.toLowerCase().includes(q) || f.path.toLowerCase().includes(q) || f.desc.toLowerCase().includes(q));
  });



  let isModelMenuOpen = $state(false);
  let isSettingsPanelOpen = $state(false);
  let isModeMenuOpen = $state(false);
  let isToolsMenuOpen = $state(false);
  let isAttachMenuOpen = $state(false);
  let searchQuery = $state('');
  let toolsSearchQuery = $state('');
  let editorRef = $state<HTMLDivElement | null>(null);
  let savedEditorRange: Range | null = null;

  function saveEditorSelection() {
    if (!editorRef) return;
    const sel = window.getSelection();
    if (!sel || !sel.rangeCount) return;
    const range = sel.getRangeAt(0);
    if (editorRef.contains(range.commonAncestorContainer)) {
      savedEditorRange = range.cloneRange();
    }
  }

  function getEditableText(container: HTMLElement | null): string {
    if (!container) return '';
    let result = '';
    for (const node of Array.from(container.childNodes)) {
      if (node.nodeType === Node.TEXT_NODE) {
        result += node.textContent;
      } else if (node.nodeType === Node.ELEMENT_NODE) {
        const el = node as HTMLElement;
        if (el.hasAttribute('data-attachment')) {
          result += el.getAttribute('data-attachment');
        } else if (el.hasAttribute('data-command')) {
          result += el.getAttribute('data-command');
        } else if (el.hasAttribute('data-mention')) {
          result += el.getAttribute('data-mention');
        } else if (el.tagName === 'BR') {
          result += '\n';
        } else if (el.tagName === 'DIV' || el.tagName === 'P') {
          if (result.length > 0 && !result.endsWith('\n')) {
            result += '\n';
          }
          result += getEditableText(el);
        } else {
          result += getEditableText(el);
        }
      }
    }
    return result;
  }

  function getTextBeforeCursorInEditable(): string {
    const sel = window.getSelection();
    if (!sel || !sel.rangeCount || !editorRef) return '';
    const range = sel.getRangeAt(0);
    const preRange = range.cloneRange();
    preRange.selectNodeContents(editorRef);
    preRange.setEnd(range.startContainer, range.startOffset);
    return preRange.toString();
  }

  function checkAutocompleteTrigger() {
    const textBeforeCursor = getTextBeforeCursorInEditable();
    if (!textBeforeCursor) {
      isSlashMenuOpen = false;
      isAtMenuOpen = false;
      return;
    }

    const slashMatch = textBeforeCursor.match(/\/([a-zA-Z0-9_-]*)$/);
    if (slashMatch) {
      isSlashMenuOpen = true;
      isAtMenuOpen = false;
      menuSearchQuery = slashMatch[1];
      menuSelectedIndex = 0;
      return;
    }

    const atMatch = textBeforeCursor.match(/@([a-zA-Z0-9_./-]*)$/);
    if (atMatch) {
      isAtMenuOpen = true;
      isSlashMenuOpen = false;
      menuSearchQuery = atMatch[1];
      menuSelectedIndex = 0;
      return;
    }

    isSlashMenuOpen = false;
    isAtMenuOpen = false;
  }

  function handleEditorInput() {
    promptText = getEditableText(editorRef);
    saveEditorSelection();
    checkAutocompleteTrigger();
  }

  function createAttachmentSvg(isFolder: boolean): SVGSVGElement {
    const svgNS = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(svgNS, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '2');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    svg.setAttribute('class', 'size-3 shrink-0 text-muted-foreground');

    if (isFolder) {
      const path = document.createElementNS(svgNS, 'path');
      path.setAttribute('d', 'M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z');
      svg.appendChild(path);
    } else {
      const p1 = document.createElementNS(svgNS, 'path');
      p1.setAttribute('d', 'M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z');
      const p2 = document.createElementNS(svgNS, 'path');
      p2.setAttribute('d', 'M14 2v4a2 2 0 0 0 2 2h4');
      svg.appendChild(p1);
      svg.appendChild(p2);
    }
    return svg;
  }

  function insertChipNode(
    type: 'command' | 'mention' | 'file' | 'folder',
    labelText: string,
    serializedValue?: string,
    tooltip?: string
  ) {
    if (!editorRef) return;
    editorRef.focus();

    const sel = window.getSelection();
    if (!sel) return;

    let range: Range;
    if (sel.rangeCount > 0 && editorRef.contains(sel.getRangeAt(0).commonAncestorContainer)) {
      range = sel.getRangeAt(0);
    } else if (savedEditorRange && editorRef.contains(savedEditorRange.commonAncestorContainer)) {
      range = savedEditorRange.cloneRange();
      sel.removeAllRanges();
      sel.addRange(range);
    } else {
      range = document.createRange();
      range.selectNodeContents(editorRef);
      range.collapse(false);
      sel.removeAllRanges();
      sel.addRange(range);
    }

    if (type === 'command' || type === 'mention') {
      const textBeforeCursor = getTextBeforeCursorInEditable();
      const match = type === 'command'
        ? textBeforeCursor.match(/\/([a-zA-Z0-9_-]*)$/)
        : textBeforeCursor.match(/@([a-zA-Z0-9_./-]*)$/);
      const replaceLen = match ? match[0].length : 0;

      if (replaceLen > 0 && range.startContainer.nodeType === Node.TEXT_NODE) {
        const textNode = range.startContainer as Text;
        const offset = range.startOffset;
        const start = Math.max(0, offset - replaceLen);
        textNode.deleteData(start, replaceLen);
        range.setStart(textNode, start);
        range.collapse(true);
      }
    }

    const span = document.createElement('span');
    span.contentEditable = 'false';

    if (type === 'file' || type === 'folder') {
      span.className = 'inline-flex items-center gap-1 bg-muted border border-border text-foreground rounded-md px-1.5 py-0.5 text-xs font-mono font-medium mx-0.5 select-none align-baseline max-w-[280px]';
      span.setAttribute('data-attachment', serializedValue || labelText);
      if (tooltip) span.title = tooltip;
      span.appendChild(createAttachmentSvg(type === 'folder'));
    } else {
      span.className = 'inline-flex items-center gap-0.5 bg-primary/15 text-primary rounded px-1.5 py-0.5 text-xs font-mono font-semibold mx-0.5 select-none align-baseline';
      span.setAttribute(type === 'command' ? 'data-command' : 'data-mention', serializedValue || labelText);
    }

    const label = document.createElement('span');
    label.className = type === 'file' || type === 'folder' ? 'truncate' : '';
    label.textContent = labelText;

    const closeBtn = document.createElement('span');
    closeBtn.textContent = '×';
    closeBtn.className = 'cursor-pointer opacity-60 hover:opacity-100 ml-0.5 text-[10px] leading-none shrink-0';
    closeBtn.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const next = span.nextSibling;
      if (next && next.nodeType === Node.TEXT_NODE && next.textContent === '\u00A0') {
        next.remove();
      }
      span.remove();
      promptText = getEditableText(editorRef);
      saveEditorSelection();
    });

    span.appendChild(label);
    span.appendChild(closeBtn);

    const space = document.createTextNode('\u00A0');

    range.insertNode(space);
    range.insertNode(span);

    range.setStartAfter(space);
    range.setEndAfter(space);
    sel.removeAllRanges();
    sel.addRange(range);
    savedEditorRange = range.cloneRange();

    promptText = getEditableText(editorRef);
    isSlashMenuOpen = false;
    isAtMenuOpen = false;
  }

  function selectSlashCommand(cmd: SlashItem) {
    insertChipNode('command', cmd.name);
  }

  function selectFileMention(file: typeof fileMentions[0]) {
    insertChipNode('mention', `@${file.path}`);
  }

  // Voice Input & Recording State
  let isRecording = $state(false);
  let recordingBarHeights = $state<number[]>([4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4]);
  let recordingInterval = $state<any>(null);
  let speechRecognition = $state<any>(null);
  let audioContext = $state<AudioContext | null>(null);
  let mediaStream = $state<MediaStream | null>(null);
  let animFrameId = $state<number | null>(null);

  function toggleVoiceRecording() {
    if (isRecording) {
      stopVoiceRecording();
    } else {
      startVoiceRecording();
    }
  }

  async function startVoiceRecording() {
    isRecording = true;

    // Focus editor and insert dictation text node at current cursor position
    if (editorRef) {
      editorRef.focus();
    }

    let dictationNode: Text | null = null;
    const sel = window.getSelection();
    if (sel && sel.rangeCount > 0 && editorRef && editorRef.contains(sel.getRangeAt(0).commonAncestorContainer)) {
      const range = sel.getRangeAt(0);
      range.deleteContents();
      dictationNode = document.createTextNode('');
      range.insertNode(dictationNode);
    } else if (editorRef) {
      dictationNode = document.createTextNode('');
      editorRef.appendChild(dictationNode);
    }

    // Web Audio API real-time microphone analyzer
    if (typeof window !== 'undefined' && navigator.mediaDevices) {
      try {
        const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
        mediaStream = stream;

        const AudioCtx = window.AudioContext || (window as any).webkitAudioContext;
        const ctx = new AudioCtx();
        audioContext = ctx;

        const source = ctx.createMediaStreamSource(stream);
        const analyser = ctx.createAnalyser();
        analyser.fftSize = 64;
        analyser.smoothingTimeConstant = 0.75;
        source.connect(analyser);

        const bufferLength = analyser.frequencyBinCount;
        const dataArray = new Uint8Array(bufferLength);

        const updateLiveBars = () => {
          if (!isRecording) return;
          analyser.getByteFrequencyData(dataArray);

          const numBars = 12;
          const step = Math.max(1, Math.floor(bufferLength / numBars));
          const updated: number[] = [];

          for (let i = 0; i < numBars; i++) {
            const val = dataArray[i * step] || 0;
            // Map 0-255 frequency level to bar height 4px - 20px
            const barHeight = Math.max(4, Math.floor((val / 255) * 16 + 4));
            updated.push(barHeight);
          }

          recordingBarHeights = updated;
          animFrameId = requestAnimationFrame(updateLiveBars);
        };

        updateLiveBars();
      } catch (err) {
        console.warn('Microphone access unavailable, using animated fallback:', err);
        if (recordingInterval) clearInterval(recordingInterval);
        recordingInterval = setInterval(() => {
          recordingBarHeights = recordingBarHeights.map(() => Math.floor(Math.random() * 14) + 4);
        }, 90);
      }
    }

    // Web Speech API live transcription
    if (typeof window !== 'undefined') {
      const SpeechRecognition = (window as any).SpeechRecognition || (window as any).webkitSpeechRecognition;
      if (SpeechRecognition) {
        try {
          const rec = new SpeechRecognition();
          rec.continuous = true;
          rec.interimResults = true;
          rec.lang = 'en-US';

          let sessionFinalText = '';

          rec.onresult = (event: any) => {
            let interimTranscript = '';
            let finalChunk = '';
            for (let i = event.resultIndex; i < event.results.length; i++) {
              if (event.results[i].isFinal) {
                finalChunk += event.results[i][0].transcript;
              } else {
                interimTranscript += event.results[i][0].transcript;
              }
            }
            if (finalChunk) {
              sessionFinalText += finalChunk;
            }

            const currentTranscript = sessionFinalText + interimTranscript;
            if (currentTranscript && dictationNode) {
              dictationNode.nodeValue = currentTranscript;
              promptText = getEditableText(editorRef);

              if (editorRef) {
                const currentSel = window.getSelection();
                if (currentSel) {
                  const range = document.createRange();
                  range.setStartAfter(dictationNode);
                  range.collapse(true);
                  currentSel.removeAllRanges();
                  currentSel.addRange(range);
                }
              }
            }
          };

          rec.onerror = (err: any) => {
            console.warn('Speech recognition error:', err);
          };

          rec.onend = () => {
            if (isRecording) {
              if (dictationNode && dictationNode.nodeValue) {
                sessionFinalText = '';
                const newRange = document.createRange();
                newRange.setStartAfter(dictationNode);
                newRange.collapse(true);
                dictationNode = document.createTextNode('');
                newRange.insertNode(dictationNode);
              }
              try { rec.start(); } catch (e) {}
            }
          };

          rec.start();
          speechRecognition = rec;
        } catch (e) {
          console.warn('Could not start SpeechRecognition:', e);
        }
      }
    }
  }

  function stopVoiceRecording() {
    isRecording = false;

    if (animFrameId) {
      cancelAnimationFrame(animFrameId);
      animFrameId = null;
    }
    if (mediaStream) {
      mediaStream.getTracks().forEach(track => track.stop());
      mediaStream = null;
    }
    if (audioContext) {
      audioContext.close();
      audioContext = null;
    }
    if (recordingInterval) {
      clearInterval(recordingInterval);
      recordingInterval = null;
    }
    if (speechRecognition) {
      try {
        speechRecognition.stop();
      } catch (e) {}
      speechRecognition = null;
    }
    recordingBarHeights = [4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4];
  }

  // File & Folder Attachments State
  let fileInputRef = $state<HTMLInputElement | null>(null);
  let folderInputRef = $state<HTMLInputElement | null>(null);

  let activeSession = $derived(store.activeSession);

  // Local Storage Persistence for Favorites and Selected Model
  let favoriteModelIds = $state<string[]>(loadFavorites());

  // Live ACP Extensions, Tools & Permissions backed by activeSession.toolsState
  let toolsState = $derived(activeSession?.toolsState ?? null);
  let extensions = $derived(toolsState?.extensions ?? []);
  let togglingExtIds = $state<Record<string, boolean>>({});
  let expandedExtIds = $state<Record<string, boolean>>({});
  let highlightedExtId = $state<string | null>(null);
  let highlightTimer: ReturnType<typeof setTimeout> | null = null;

  function getExtensionDomId(extId: string): string {
    return 'tool-ext-' + extId.replace(/[^a-zA-Z0-9_-]/g, '-');
  }

  function ensureToolsLoaded() {
    if (activeSession && !toolsState?.discovered && !toolsState?.loading) {
      store.refreshSessionTools(activeSession.id, true);
    }
  }

  $effect(() => {
    if ((isToolsMenuOpen || isSettingsPanelOpen) && activeSession && !toolsState?.discovered && !toolsState?.loading) {
      store.refreshSessionTools(activeSession.id, true);
    }
  });

  function loadFavorites(): string[] {
    try {
      const stored = localStorage.getItem('hirn_favorite_models');
      return stored ? JSON.parse(stored) : ['local/gemma-4-9b-it', 'anthropic/claude-3-5-sonnet'];
    } catch {
      return ['local/gemma-4-9b-it', 'anthropic/claude-3-5-sonnet'];
    }
  }

  function deriveParentPermission(ext: AcpExtensionItem): ParentPermissionState {
    if (!ext.tools || ext.tools.length === 0) return 'default';
    const first = ext.tools[0].permission;
    if (ext.tools.every(t => t.permission === first)) return first;
    return 'per_tool';
  }

  function getExtensionIcon(ext: AcpExtensionItem) {
    if (ext.category === 'mcp') return Plug;
    const lower = ext.name.toLowerCase();
    if (lower.includes('developer')) return Terminal;
    if (lower.includes('autovisual')) return Sparkles;
    if (lower.includes('apps')) return Layers;
    if (lower.includes('code_execution') || lower.includes('analyze')) return Code;
    if (lower.includes('summon')) return Bot;
    return Wrench;
  }

  async function handleToggleExtension(ext: AcpExtensionItem) {
    if (!activeSession || !toolsState?.supportsDynamicExtensions || !ext.rawConfig || togglingExtIds[ext.id]) {
      return;
    }
    togglingExtIds[ext.id] = true;
    try {
      await store.toggleSessionExtension(activeSession.id, ext.id, !ext.activeInSession);
    } finally {
      togglingExtIds[ext.id] = false;
    }
  }

  async function handleParentPermissionChange(ext: AcpExtensionItem, value: string) {
    if (value === 'per_tool') {
      expandedExtIds[ext.id] = true;
      return;
    }
    if (!activeSession || (value !== 'allow' && value !== 'ask' && value !== 'off')) return;
    await store.setToolPermissions(
      activeSession.id,
      ext.tools.map(t => t.name),
      value as ExplicitToolPermission
    );
  }

  async function handleSubToolPermissionChange(toolName: string, value: string) {
    if (!activeSession || (value !== 'allow' && value !== 'ask' && value !== 'off')) return;
    await store.setToolPermissions(activeSession.id, [toolName], value as ExplicitToolPermission);
  }

  function togglePopover(name: 'model' | 'mode' | 'tools' | 'attach', e?: Event) {
    if (e) e.stopPropagation();
    isModelMenuOpen = name === 'model' ? !isModelMenuOpen : false;
    isModeMenuOpen = name === 'mode' ? !isModeMenuOpen : false;
    isToolsMenuOpen = name === 'tools' ? !isToolsMenuOpen : false;
    isAttachMenuOpen = name === 'attach' ? !isAttachMenuOpen : false;
    if (name === 'tools' && isToolsMenuOpen) {
      ensureToolsLoaded();
    }
  }

  function openToolsSettings(e?: Event, targetExt?: AcpExtensionItem) {
    if (e) e.stopPropagation();
    isModelMenuOpen = false;
    isModeMenuOpen = false;
    isToolsMenuOpen = false;
    isAttachMenuOpen = false;
    isSettingsPanelOpen = true;
    ensureToolsLoaded();

    if (targetExt) {
      expandedExtIds[targetExt.id] = true;
      highlightedExtId = targetExt.id;
      if (highlightTimer) clearTimeout(highlightTimer);
      highlightTimer = setTimeout(() => {
        highlightedExtId = null;
        highlightTimer = null;
      }, 1600);
    }

    setTimeout(() => {
      const target = (targetExt ? document.getElementById(getExtensionDomId(targetExt.id)) : null)
        ?? document.getElementById('tools-permissions-section');
      if (target) {
        target.scrollIntoView({ behavior: 'smooth', block: targetExt ? 'center' : 'start' });
      }
    }, 80);
  }

  // Unified Attachment Menu Triggers
  function toggleAttachMenu(e: Event) {
    togglePopover('attach', e);
  }

  function insertResolvedAttachment(rawPath: string, isFolder: boolean) {
    const resolved = resolveAttachmentPath(rawPath, activeSession?.cwd || 'C:\\dev\\hirn', isFolder);
    insertChipNode(isFolder ? 'folder' : 'file', resolved.label, resolved.token, resolved.fullPath);
  }

  async function pickNativePaths(isFolder: boolean) {
    isAttachMenuOpen = false;
    try {
      const { open } = await import('@tauri-apps/plugin-dialog');
      const selected = await open({
        multiple: true,
        directory: isFolder,
        defaultPath: activeSession?.cwd
      });
      if (!selected) return;
      const paths = Array.isArray(selected) ? selected : [selected];
      for (const p of paths) {
        if (typeof p === 'string' && p.trim()) {
          insertResolvedAttachment(p, isFolder);
        }
      }
    } catch {
      if (isFolder) {
        folderInputRef?.click();
      } else {
        fileInputRef?.click();
      }
    }
  }

  async function handleAttachFiles() {
    await pickNativePaths(false);
  }

  async function handleAttachFolder() {
    await pickNativePaths(true);
  }

  function handleFileInputChange(e: Event) {
    const target = e.target as HTMLInputElement;
    if (target.files) {
      for (const f of Array.from(target.files)) {
        insertResolvedAttachment(f.name, false);
      }
      target.value = '';
    }
  }

  function handleFolderInputChange(e: Event) {
    const target = e.target as HTMLInputElement;
    if (target.files && target.files.length > 0) {
      const firstFile = target.files[0];
      const folderName = firstFile.webkitRelativePath.split('/')[0] || firstFile.name;
      insertResolvedAttachment(folderName, true);
      target.value = '';
    }
  }

  let totalActiveToolsCount = $derived(() => {
    const active = extensions.filter(e => e.activeInSession);
    const sum = active.reduce(
      (acc, ext) => acc + ext.tools.filter(t => t.permission !== 'off').length,
      0
    );
    if (sum === 0 && active.length > 0 && active.every(ext => ext.tools.length === 0)) {
      return active.length;
    }
    return sum;
  });

  let filteredExtensions = $derived(() => {
    const query = toolsSearchQuery.trim().toLowerCase();
    if (!query) return extensions;
    return extensions.filter(e =>
      e.displayName.toLowerCase().includes(query) ||
      e.name.toLowerCase().includes(query) ||
      (e.description ?? '').toLowerCase().includes(query) ||
      e.tools.some(t =>
        t.name.toLowerCase().includes(query) ||
        t.displayName.toLowerCase().includes(query)
      )
    );
  });

  function groupExtensionsByCategory(items: AcpExtensionItem[]) {
    const sections: { header: string; items: AcpExtensionItem[] }[] = [
      { header: 'MCP Servers', items: items.filter(e => e.category === 'mcp') },
      { header: 'Built-In Tools', items: items.filter(e => e.category === 'builtin') },
      { header: 'Platform Extensions', items: items.filter(e => e.category === 'platform') }
    ];
    return sections.filter(s => s.items.length > 0);
  }

  let groupedExtensions = $derived(() => groupExtensionsByCategory(filteredExtensions()));
  let groupedSidebarExtensions = $derived(() => groupExtensionsByCategory(extensions));

  function saveFavorites(favs: string[]) {
    favoriteModelIds = favs;
    try {
      localStorage.setItem('hirn_favorite_models', JSON.stringify(favs));
    } catch (e) {
      console.warn('Failed to save favorites to localStorage', e);
    }
  }

  function selectModel(modelId: string) {
    if (activeSession) {
      activeSession.selectedModelId = modelId;
      try {
        localStorage.setItem('hirn_selected_model', modelId);
      } catch (e) {
        console.warn('Failed to save selected model to localStorage', e);
      }
    }
    isModelMenuOpen = false;
  }

  function toggleFavorite(event: Event, modelId: string) {
    event.stopPropagation();
    if (favoriteModelIds.includes(modelId)) {
      saveFavorites(favoriteModelIds.filter(id => id !== modelId));
    } else {
      saveFavorites([...favoriteModelIds, modelId]);
    }
  }

  let availableModels = $derived(activeSession?.availableModels ?? []);
  let selectedModel = $derived(
    availableModels.find(m => m.id === activeSession?.selectedModelId) ?? availableModels[0]
  );
  let isWorking = $derived(activeSession?.status === 'working' || activeSession?.status === 'waiting_for_input');
  let isThinkingSupported = $derived(!!activeSession?.thoughtLevelConfig);
  let thoughtLevels = $derived(activeSession?.thoughtLevelConfig?.levels ?? []);
  let thinkingEffort = $derived(activeSession?.thoughtLevelConfig?.currentValue ?? 'off');
  let thinkingIdx = $derived(thoughtLevels.findIndex(l => l.value === thinkingEffort));

  let modeConfig = $derived(
    activeSession?.modeConfig ?? (activeSession ? store.getDefaultModeConfig(activeSession.agentId) : null)
  );
  let currentMode = $derived(modeConfig?.modes.find(m => m.id === modeConfig.currentModeId) ?? modeConfig?.modes[0]);

  function setThinkingLevel(value: string) {
    if (!activeSession?.thoughtLevelConfig) return;
    store.setThinkingLevel(activeSession.id, value);
  }

  let filteredModels = $derived(() => {
    if (!activeSession) return [];
    const query = searchQuery.trim().toLowerCase();
    if (!query) return availableModels;
    return availableModels.filter(
      m => m.name.toLowerCase().includes(query) || m.provider.toLowerCase().includes(query)
    );
  });

  let groupedModels = $derived(() => {
    const all = filteredModels();
    const favorites = all.filter(m => favoriteModelIds.includes(m.id));
    const regularMap = new Map<string, AcpModel[]>();

    for (const m of all) {
      const list = regularMap.get(m.provider) || [];
      list.push(m);
      regularMap.set(m.provider, list);
    }

    const groups: { header: string; models: AcpModel[] }[] = [];

    if (favorites.length > 0 && !searchQuery) {
      groups.push({ header: 'Favorite', models: favorites });
    }

    for (const [provider, models] of regularMap.entries()) {
      groups.push({ header: provider, models });
    }

    return groups;
  });

  function focusPromptWindowAtStart() {
    if (!editorRef) return;
    editorRef.focus();
    const sel = window.getSelection();
    if (!sel) return;
    const range = document.createRange();
    if (editorRef.firstChild) {
      range.setStart(editorRef.firstChild, 0);
    } else {
      range.setStart(editorRef, 0);
    }
    range.collapse(true);
    sel.removeAllRanges();
    sel.addRange(range);
  }

  let currentActiveSessionId = $state<string | null>(null);
  let messagesScrollRef = $state<HTMLDivElement | null>(null);

  $effect(() => {
    const sid = activeSession?.id ?? null;
    if (sid && sid !== currentActiveSessionId) {
      currentActiveSessionId = sid;
      promptText = '';
      if (editorRef) editorRef.innerHTML = '';
      isModelMenuOpen = false;
      isModeMenuOpen = false;
      isToolsMenuOpen = false;
      isAttachMenuOpen = false;
      requestAnimationFrame(() => {
        if (messagesScrollRef) {
          messagesScrollRef.scrollTop = messagesScrollRef.scrollHeight;
        }
        focusPromptWindowAtStart();
      });
    }
  });

  $effect(() => {
    if (store.autoStartRecording && activeSession) {
      store.autoStartRecording = false;
      startVoiceRecording();
    }
  });

  $effect(() => {
    const count = activeSession?.pendingPermissions?.length ?? 0;
    if (count > 0) {
      requestAnimationFrame(() => {
        if (messagesScrollRef) {
          messagesScrollRef.scrollTop = messagesScrollRef.scrollHeight;
        }
      });
    }
  });

  function handleStop() {
    if (!activeSession) return;
    store.stopSession(activeSession.id);
  }

  function handleSubmit() {
    if (isWorking) return;
    const messageText = getEditableText(editorRef).trim();
    if (!messageText || !activeSession) return;
    if (isRecording) {
      stopVoiceRecording();
    }
    store.sendMessage(activeSession.id, messageText);
    promptText = '';
    savedEditorRange = null;
    if (editorRef) editorRef.innerHTML = '';
  }

  function scrollSelectedIntoView() {
    requestAnimationFrame(() => {
      const el = document.querySelector('[data-menu-selected="true"]') as HTMLElement | null;
      el?.scrollIntoView({ block: 'nearest' });
    });
  }

  function handleKeyDown(event: KeyboardEvent) {
    if (isSlashMenuOpen) {
      const items = flatSlashCommands();
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        menuSelectedIndex = (menuSelectedIndex + 1) % Math.max(items.length, 1);
        scrollSelectedIntoView();
        return;
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault();
        menuSelectedIndex = (menuSelectedIndex - 1 + items.length) % Math.max(items.length, 1);
        scrollSelectedIntoView();
        return;
      }
      if ((event.key === 'Enter' || event.key === 'Tab') && items[menuSelectedIndex]) {
        event.preventDefault();
        selectSlashCommand(items[menuSelectedIndex]);
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        isSlashMenuOpen = false;
        return;
      }
    }

    if (isAtMenuOpen) {
      const items = filteredFileMentions();
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        menuSelectedIndex = (menuSelectedIndex + 1) % Math.max(items.length, 1);
        scrollSelectedIntoView();
        return;
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault();
        menuSelectedIndex = (menuSelectedIndex - 1 + items.length) % Math.max(items.length, 1);
        scrollSelectedIntoView();
        return;
      }
      if ((event.key === 'Enter' || event.key === 'Tab') && items[menuSelectedIndex]) {
        event.preventDefault();
        selectFileMention(items[menuSelectedIndex]);
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        isAtMenuOpen = false;
        return;
      }
    }

    if (event.key === 'Enter' && !event.shiftKey) {
      event.preventDefault();
      handleSubmit();
    }
  }

  onMount(() => {
    keybindingStore.registerCommand('popover:toggle-model', () => togglePopover('model'));
    keybindingStore.registerCommand('popover:toggle-mode', () => togglePopover('mode'));
    keybindingStore.registerCommand('popover:toggle-tools', () => togglePopover('tools'));
    keybindingStore.registerCommand('popover:toggle-attach', () => togglePopover('attach'));
    keybindingStore.registerCommand('voice:toggle-recording', () => toggleVoiceRecording());
    keybindingStore.registerCommand('sidebar:toggle-settings', () => { isSettingsPanelOpen = !isSettingsPanelOpen; });
    keybindingStore.registerCommand('popover:close-all', () => {
      const hadOpen =
        isModelMenuOpen ||
        isModeMenuOpen ||
        isToolsMenuOpen ||
        isAttachMenuOpen ||
        isSettingsPanelOpen ||
        isSlashMenuOpen ||
        isAtMenuOpen;
      isModelMenuOpen = false;
      isModeMenuOpen = false;
      isToolsMenuOpen = false;
      isAttachMenuOpen = false;
      isSettingsPanelOpen = false;
      isSlashMenuOpen = false;
      isAtMenuOpen = false;
      (document.activeElement as HTMLElement)?.blur();
      if (!hadOpen && isWorking) {
        handleStop();
      }
    });
    keybindingStore.registerCommand('chat:send-prompt', () => handleSubmit());
    keybindingStore.registerCommand('sidebar:open-settings', () => {
      isModelMenuOpen = false;
      isModeMenuOpen = false;
      isSettingsPanelOpen = true;
    });
    keybindingStore.registerCommand('attach:files', () => handleAttachFiles());
    keybindingStore.registerCommand('attach:folder', () => handleAttachFolder());

    for (let i = 0; i < 9; i++) {
      keybindingStore.registerCommand(`model:select-index-${i}`, () => {
        const available = activeSession?.availableModels || [];
        const favs = favoriteModelIds.map(id => available.find(m => m.id === id)).filter((m): m is AcpModel => !!m);
        const list = favs.length > 0 ? favs : available;
        if (list[i]) {
          selectModel(list[i].id);
          isModelMenuOpen = false;
        }
      });
      keybindingStore.registerCommand(`mode:select-index-${i}`, () => {
        if (modeConfig?.modes[i] && activeSession) {
          store.setMode(activeSession.id, modeConfig.modes[i].id);
          isModeMenuOpen = false;
        }
      });
    }

    keybindingStore.registerCommand('thinking:set-off', () => { setThinkingLevel('off'); isModeMenuOpen = false; });
    keybindingStore.registerCommand('thinking:set-low', () => { setThinkingLevel('low'); isModeMenuOpen = false; });
    keybindingStore.registerCommand('thinking:set-mid', () => { setThinkingLevel('mid'); isModeMenuOpen = false; });
    keybindingStore.registerCommand('thinking:set-high', () => { setThinkingLevel('high'); isModeMenuOpen = false; });
    keybindingStore.registerCommand('thinking:set-max', () => { setThinkingLevel('max'); isModeMenuOpen = false; });
  });

  function handleGlobalKeyUp(event: KeyboardEvent) {
    keybindingStore.handleKeyUp(event);
  }

  function handleGlobalKeyDown(event: KeyboardEvent) {
    if (event.key === 'Control' || event.key === 'Alt' || event.key === 'Meta') {
      keybindingStore.setCtrlPressed(true);
    }

    const currentContext = isModelMenuOpen ? 'model_popover' : isModeMenuOpen ? 'mode_popover' : isAttachMenuOpen ? 'attach_popover' : 'global';
    
    // Delegate event to modular keybinding store
    keybindingStore.handleKeyEvent(event, currentContext);
  }

  function handleBackdropClick(e: MouseEvent) {
    const target = e.target as HTMLElement;
    if (!target.closest('.model-picker-container')) {
      isModelMenuOpen = false;
    }
    if (!target.closest('.mode-picker-container')) {
      isModeMenuOpen = false;
    }
    if (!target.closest('.tools-picker-container')) {
      isToolsMenuOpen = false;
    }
    if (!target.closest('.attach-picker-container')) {
      isAttachMenuOpen = false;
    }
  }

  function focusInput(node: HTMLElement) {
    node.focus();
  }

  function formatModeLabel(raw?: string): string {
    if (!raw) return 'Mode';
    return raw
      .replace(/[_-]+/g, ' ')
      .replace(/\b\w/g, (ch) => ch.toUpperCase());
  }

  function getModeIcon(modeId?: string) {
    if (!modeId) return Brain;
    const lower = modeId.toLowerCase();
    if (lower.includes('smart')) return Sparkles;
    if (lower.includes('approve') || lower.includes('guard') || lower.includes('secure')) return ShieldCheck;
    if (lower.includes('auto') || lower.includes('agent')) return Zap;
    if (lower.includes('ask') || lower.includes('chat')) return MessageSquare;
    if (lower.includes('plan') || lower.includes('think') || lower.includes('reason')) return Brain;
    if (lower.includes('research') || lower.includes('explore')) return Compass;
    if (lower.includes('code') || lower.includes('dev')) return Code;
    return Brain;
  }

  type RenderedPart =
    | { type: 'thought'; text: string }
    | { type: 'text'; text: string }
    | { type: 'tool_calls'; items: ToolCall[] };

  function groupMessageParts(msg: ChatMessage): RenderedPart[] {
    if (!msg.parts || msg.parts.length === 0) return [];
    const byId = new Map((msg.toolCalls ?? []).map(tc => [tc.id, tc]));
    const groups: RenderedPart[] = [];
    for (const part of msg.parts) {
      if (part.type === 'tool_call') {
        const tc = byId.get(part.toolCallId);
        if (!tc) continue;
        const last = groups[groups.length - 1];
        if (last && last.type === 'tool_calls') {
          last.items.push(tc);
        } else {
          groups.push({ type: 'tool_calls', items: [tc] });
        }
      } else {
        groups.push(part);
      }
    }
    return groups;
  }
</script>

<svelte:window onkeydown={handleGlobalKeyDown} onkeyup={handleGlobalKeyUp} onblur={() => keybindingStore.setCtrlPressed(false)} onclick={handleBackdropClick} />

<div class="flex-1 flex h-full min-h-0 bg-background text-foreground overflow-hidden">
  <div class="flex-1 flex flex-col h-full min-w-0 relative">
    {#if activeSession}
    <!-- Header with centered Model picker (LibreChat Style) -->
    <header class="flex items-center justify-between px-6 py-3 border-b border-border/60 bg-background relative z-40">
      <div class="flex flex-col min-w-0">
        <h2 class="text-sm font-bold text-foreground truncate max-w-[200px] sm:max-w-xs">{activeSession.title}</h2>
        <div class="flex items-center gap-1.5 mt-0.5">
          <span class="text-[10px] text-muted-foreground bg-muted px-1.5 py-0.5 rounded font-mono border border-border/30">{activeSession.agentName}</span>
          {#if currentMode}
            <Badge variant="outline" class="text-[10px] font-mono py-0 px-1.5 h-4">{formatModeLabel(currentMode.name)}</Badge>
          {/if}
        </div>
      </div>

      <div class="flex items-center gap-3">
        <span class="text-[10px] text-muted-foreground bg-muted px-2 py-1 rounded border border-border/30 font-medium">
          {activeSession.status === 'waiting_for_input' ? 'waiting for approval' : activeSession.status}
        </span>
      </div>
    </header>

    {#if activeSession.messages.length > 0}
      <!-- Chat Messages Feed -->
      <div bind:this={messagesScrollRef} class="flex-1 min-h-0 overflow-y-auto px-4 py-6 md:px-8 scrollbar-thin">
        <div class="max-w-[768px] mx-auto flex flex-col gap-6">
          {#each activeSession.messages as msg (msg.id)}
            {@const usedCtx = msg.contextTokens ?? 6144}
            {@const maxCtx = msg.maxContextTokens ?? selectedModel?.contextWindow ?? 128000}
            {@const pctCtx = Math.min(100, Math.round((usedCtx / maxCtx) * 1000) / 10)}
            {@const usedStr = usedCtx >= 1000 ? `${(usedCtx / 1000).toFixed(1)}k` : `${usedCtx}`}
            {@const maxStr = maxCtx >= 1000 ? `${(maxCtx / 1000).toFixed(0)}k` : `${maxCtx}`}
            <div class="flex flex-col gap-2">
              {#if msg.role === 'user'}
                <!-- User message: rounded card bubble -->
                <div class="flex justify-end">
                  <div class="bg-muted rounded-2xl px-4 py-2.5 max-w-[85%]">
                    <UserMessageContent content={msg.content} />
                  </div>
                </div>
              {:else if msg.isError || msg.errorDetails || msg.content?.startsWith('⚠️')}
                <ErrorCard message={msg} />
              {:else}
                <!-- Assistant message: chronological parts with compact tool calls and formatted markdown -->
                <div class="flex flex-col gap-2.5">
                  {#if msg.parts && msg.parts.length > 0}
                    {#each groupMessageParts(msg) as part}
                      {#if part.type === 'thought'}
                        <details class="rounded-lg border border-border/60 bg-muted/25 px-2.5 py-1.5 text-xs text-muted-foreground group">
                          <summary class="font-medium text-foreground/80 cursor-pointer list-none flex items-center justify-between">
                            <span>Thought Process</span>
                            <ChevronDown class="size-3.5 text-muted-foreground/60 transition-transform group-open:rotate-180" />
                          </summary>
                          <div class="mt-2 pt-2 border-t border-border/40">
                            <MarkdownContent content={part.text} class="hirn-markdown-muted" />
                          </div>
                        </details>
                      {:else if part.type === 'tool_calls'}
                        <div class="flex flex-col gap-1">
                          {#each part.items as tool (tool.id)}
                            <ToolExecutionCard toolCall={tool} />
                          {/each}
                        </div>
                      {:else}
                        <MarkdownContent content={part.text} />
                      {/if}
                    {/each}
                  {:else}
                    {#if msg.thoughts}
                      <details class="rounded-lg border border-border/60 bg-muted/25 px-2.5 py-1.5 text-xs text-muted-foreground group">
                        <summary class="font-medium text-foreground/80 cursor-pointer list-none flex items-center justify-between">
                          <span>Thought Process</span>
                          <ChevronDown class="size-3.5 text-muted-foreground/60 transition-transform group-open:rotate-180" />
                        </summary>
                        <div class="mt-2 pt-2 border-t border-border/40">
                          <MarkdownContent content={msg.thoughts} class="hirn-markdown-muted" />
                        </div>
                      </details>
                    {/if}

                    {#if msg.toolCalls}
                      <div class="flex flex-col gap-1">
                        {#each msg.toolCalls as tool (tool.id)}
                          <ToolExecutionCard toolCall={tool} />
                        {/each}
                      </div>
                    {/if}

                    {#if msg.content}
                      <MarkdownContent content={msg.content} />
                    {/if}
                  {/if}

                  <!-- Response actions -->
                  <div class="flex items-center gap-0.5 mt-1.5 select-none">
                    <!-- Refresh / Regenerate -->
                    <button
                      type="button"
                      class="p-1 rounded-md text-muted-foreground/40 hover:text-muted-foreground hover:bg-muted/60 transition-colors"
                      title="Regenerate response"
                    >
                      <RefreshCw class="size-3.5" />
                    </button>

                    <!-- Thumbs up -->
                    <button
                      type="button"
                      class="p-1 rounded-md text-muted-foreground/40 hover:text-muted-foreground hover:bg-muted/60 transition-colors"
                      title="Good response"
                    >
                      <ThumbsUp class="size-3.5" />
                    </button>

                    <!-- Thumbs down -->
                    <button
                      type="button"
                      class="p-1 rounded-md text-muted-foreground/40 hover:text-muted-foreground hover:bg-muted/60 transition-colors"
                      title="Bad response"
                    >
                      <ThumbsDown class="size-3.5" />
                    </button>

                    <!-- Branch conversation -->
                    <button
                      type="button"
                      class="p-1 rounded-md text-muted-foreground/40 hover:text-muted-foreground hover:bg-muted/60 transition-colors"
                      title="Branch from here"
                    >
                      <GitBranch class="size-3.5" />
                    </button>

                    <!-- Multi-model switch -->
                    <button
                      type="button"
                      class="p-1 rounded-md text-muted-foreground/40 hover:text-muted-foreground hover:bg-muted/60 transition-colors"
                      title="Re-run with different model"
                    >
                      <Repeat class="size-3.5" />
                    </button>

                    <!-- Diagnostics info icon with hover popover (seamless hover bridge & expanded card design) -->
                    <div class="relative group/info ml-auto">
                      <button
                        type="button"
                        class="px-1.5 py-0.5 rounded-md text-[11px] font-mono text-muted-foreground/50 hover:text-muted-foreground hover:bg-muted/60 transition-colors"
                        title="Response diagnostics"
                      >
                        {usedStr} tokens
                      </button>
                      <div
                        class="absolute bottom-full right-0 mb-0 pb-2 opacity-0 pointer-events-none group-hover/info:opacity-100 group-hover/info:pointer-events-auto transition-opacity duration-150 z-50"
                      >
                        <div class="w-64 p-3 rounded-2xl bg-popover border border-border shadow-2xl text-xs flex flex-col gap-2 font-sans select-text">
                          <div class="flex items-center justify-between border-b border-border/50 pb-2">
                            <span class="font-semibold text-foreground truncate max-w-[150px]">{selectedModel?.name ?? 'model'}</span>
                            <span class="text-[10px] text-muted-foreground bg-muted px-1.5 py-0.5 rounded font-mono border border-border/30 shrink-0">{selectedModel?.provider ?? 'Local'}</span>
                          </div>

                          <div class="grid grid-cols-2 gap-2 text-[11px] font-mono">
                            <div class="flex flex-col bg-muted/40 p-2 rounded-xl border border-border/30">
                              <span class="text-[9px] text-muted-foreground uppercase font-sans font-medium">Speed</span>
                              <span class="text-foreground font-semibold">{msg.tokensPerSec ?? 42} tok/s</span>
                            </div>
                            <div class="flex flex-col bg-muted/40 p-2 rounded-xl border border-border/30">
                              <span class="text-[9px] text-muted-foreground uppercase font-sans font-medium">Latency</span>
                              <span class="text-foreground font-semibold">{msg.latencyMs ?? 320} ms</span>
                            </div>
                            <div class="flex flex-col bg-muted/40 p-2 rounded-xl border border-border/30 col-span-2">
                              <div class="flex items-center justify-between">
                                <span class="text-[9px] text-muted-foreground uppercase font-sans font-medium">Context Window</span>
                                <span class="text-foreground font-semibold font-mono text-[10px]">{usedStr} / {maxStr} ({pctCtx}%)</span>
                              </div>
                              <div class="w-full h-1.5 rounded-full bg-muted mt-1.5 overflow-hidden">
                                <div class="h-full bg-primary rounded-full transition-all" style="width: {pctCtx}%"></div>
                              </div>
                            </div>
                          </div>
                        </div>
                      </div>
                    </div>
                  </div>
                </div>
              {/if}
            </div>
          {/each}

          {#if activeSession.pendingPermissions && activeSession.pendingPermissions.length > 0}
            <div class="flex flex-col gap-2">
              {#each activeSession.pendingPermissions as req (req.requestId)}
                <PermissionRequestCard
                  request={req}
                  onRespond={(reqId, optId) => store.resolvePermission(activeSession.id, reqId, optId)}
                />
              {/each}
            </div>
          {/if}
        </div>
      </div>

      <!-- Floating Input Bar at Bottom (when messages exist) -->
      <div class="p-4 md:pb-6 bg-background">
        <div class="max-w-[768px] mx-auto w-full relative">
          {@render promptWindow()}
        </div>
      </div>
    {:else}
      <!-- Redesigned Empty Chat View: Centered Prompt Window + Recently Used App Icons -->
      <div class="flex-1 flex flex-col items-center justify-center p-4 md:p-6 bg-background">
        <div class="max-w-[768px] w-full flex flex-col items-center gap-6">
          <div class="w-full relative">
            {@render promptWindow()}
          </div>

          <!-- Recently Used Apps / Tools Row Underneath (Chrome New-Tab Style Rounded Squares) -->
          <div class="flex flex-col items-center gap-3 w-full mt-4">
            <div class="flex items-center justify-center flex-wrap gap-6">
              {#each recentApps as app}
                <button
                  onclick={() => {
                    promptText = app.prompt;
                    if (editorRef) {
                      editorRef.innerText = app.prompt;
                      editorRef.focus();
                    }
                  }}
                  class="flex flex-col items-center gap-2 group cursor-pointer transition-all"
                  title="Use {app.name}"
                >
                  <div class="size-12 rounded-2xl bg-card hover:bg-muted border border-border/80 group-hover:border-border flex items-center justify-center shadow-xs group-hover:shadow-md group-hover:scale-105 active:scale-95 transition-all">
                    <app.icon class="size-5 text-foreground/80 group-hover:text-primary transition-colors shrink-0" />
                  </div>
                  <span class="text-[11px] font-medium text-muted-foreground group-hover:text-foreground transition-colors max-w-[80px] truncate text-center">
                    {app.name}
                  </span>
                </button>
              {/each}
            </div>
          </div>
        </div>
      </div>
    {/if}

    <!-- Hidden HTML input elements -->
    <input
      type="file"
      multiple
      bind:this={fileInputRef}
      onchange={handleFileInputChange}
      style="display: none;"
    />
    <input
      type="file"
      webkitdirectory
      bind:this={folderInputRef}
      onchange={handleFolderInputChange}
      style="display: none;"
    />
  {:else}
    <div class="flex-1 flex flex-col items-center justify-center text-center gap-3">
      <Compass class="size-10 text-gray-500 animate-spin" />
    </div>
  {/if}
</div>

  <!-- Inline Settings Sidebar Panel (Next to chat window) -->
  {#if isSettingsPanelOpen}
    <aside 
      class="w-[360px] h-full border-l border-border bg-card/30 flex flex-col shrink-0 animate-in slide-in-from-right duration-150 relative z-20"
    >
      <!-- Sidebar Header -->
      <div class="flex items-center justify-between px-4 py-3.5 border-b border-border/60 bg-background">
        <div class="flex items-center gap-2 min-w-0">
          <Sparkles class="size-4 text-primary shrink-0" />
          <div class="flex flex-col min-w-0">
            <h3 class="text-sm font-semibold text-foreground truncate">Settings</h3>
            {#if activeSession}
              <span class="text-[10px] text-muted-foreground font-mono truncate">{activeSession.agentName}</span>
            {/if}
          </div>
        </div>
        <button 
          onclick={() => isSettingsPanelOpen = false}
          class="p-1 rounded-md text-muted-foreground hover:text-foreground hover:bg-muted transition-colors cursor-pointer shrink-0"
          title="Close settings sidebar"
        >
          <X class="size-4" />
        </button>
      </div>

      <!-- Scrollable Content -->
      <div class="flex-1 overflow-y-auto p-4 space-y-6 scrollbar-thin">
        <!-- 1. Search Box -->
        <div class="relative">
          <Search class="absolute left-3 top-1/2 -translate-y-1/2 size-4 text-muted-foreground" />
          <input
            type="text"
            placeholder="Search models..."
            class="w-full bg-muted/60 border border-border rounded-xl pl-9 pr-8 py-2 text-xs text-foreground placeholder-muted-foreground/60 outline-none focus:ring-1 focus:ring-primary transition-all"
            bind:value={searchQuery}
          />
          {#if searchQuery}
            <button 
              onclick={() => searchQuery = ''}
              class="absolute right-2.5 top-1/2 -translate-y-1/2 text-muted-foreground hover:text-foreground"
            >
              <X class="size-3.5" />
            </button>
          {/if}
        </div>

        <!-- 2. Models List -->
        <div class="space-y-4">
          <div class="flex items-center justify-between">
            <span class="text-xs font-semibold text-muted-foreground uppercase tracking-wider font-mono">Available Models</span>
            <span class="text-[10px] font-mono text-muted-foreground">{filteredModels().length} model(s)</span>
          </div>

          {#each groupedModels() as group}
            <div class="space-y-1">
              <div class="text-[10px] font-bold text-muted-foreground/70 uppercase tracking-wider px-1 font-mono">
                {group.header}
              </div>
              {#each group.models as model}
                <button
                  onclick={() => { selectModel(model.id); }}
                  class="w-full flex items-center justify-between p-2.5 rounded-xl text-xs text-left transition-all cursor-pointer border {model.id === activeSession?.selectedModelId ? 'bg-primary/10 border-primary text-foreground font-medium shadow-xs' : 'bg-muted/30 border-transparent hover:bg-muted/70 text-foreground/80'}"
                >
                  <div class="flex items-center gap-2.5 min-w-0">
                    <span class="size-6 rounded-lg bg-background flex items-center justify-center text-[10px] font-mono border border-border shrink-0 font-bold">
                      {#if model.provider.includes('Google')}G{:else if model.provider.includes('Anthropic')}A{:else if model.provider.includes('Meta')}M{:else if model.provider.includes('LMStudio')}LM{:else}L{/if}
                    </span>
                    <div class="flex flex-col min-w-0">
                      <span class="truncate font-medium">{model.name}</span>
                      <span class="text-[10px] text-muted-foreground/70 font-mono truncate">{model.provider}</span>
                    </div>
                  </div>
                  <div class="flex items-center gap-1.5 shrink-0">
                    <span
                      onclick={(e) => toggleFavorite(e, model.id)}
                      onkeydown={(e) => { if (e.key === 'Enter' || e.key === ' ') toggleFavorite(e, model.id); }}
                      role="button"
                      tabindex="0"
                      class="p-1 hover:text-yellow-400 text-muted-foreground/40 transition-colors cursor-pointer"
                    >
                      <Star class="size-3.5 {favoriteModelIds.includes(model.id) ? 'fill-yellow-400 text-yellow-400' : ''}" />
                    </span>
                    {#if model.id === activeSession?.selectedModelId}
                      <Check class="size-4 text-emerald-400 shrink-0" />
                    {/if}
                  </div>
                </button>
              {/each}
            </div>
          {/each}
        </div>

        <!-- 3. Agent Mode Section -->
        {#if modeConfig && modeConfig.modes.length > 0}
        <div class="space-y-2 pt-3 border-t border-border">
          <div class="flex items-center gap-2 mb-1">
            <Compass class="size-3.5 text-primary" />
            <span class="text-xs font-semibold text-muted-foreground uppercase tracking-wider font-mono">Agent Mode</span>
          </div>
          <div class="grid grid-cols-1 gap-1.5">
            {#each modeConfig.modes as m}
              <button
                onclick={() => { if (activeSession) store.setMode(activeSession.id, m.id); }}
                class="w-full flex items-center justify-between p-2.5 rounded-xl text-xs text-left transition-all cursor-pointer border {m.id === modeConfig.currentModeId ? 'bg-primary/10 border-primary text-foreground font-medium shadow-xs' : 'bg-muted/30 border-transparent hover:bg-muted/70 text-foreground/80'}"
              >
                <div class="flex flex-col min-w-0">
                  <span class="font-medium">{formatModeLabel(m.name)}</span>
                  {#if m.description}
                    <span class="text-[10px] text-muted-foreground/70 truncate">{m.description}</span>
                  {/if}
                </div>
                {#if m.id === modeConfig.currentModeId}
                  <Check class="size-4 text-emerald-400 shrink-0 ml-2" />
                {/if}
              </button>
            {/each}
          </div>
        </div>
        {/if}

        <!-- 4. Thinking Effort Section -->
        {#if isThinkingSupported && thoughtLevels.length > 1}
        <div class="space-y-3 pt-3 border-t border-border">
          <div class="flex items-center justify-between">
            <div class="flex items-center gap-2">
              <Brain class="size-3.5 text-primary" />
              <span class="text-xs font-semibold text-muted-foreground uppercase tracking-wider font-mono">Thinking Budget</span>
            </div>
            <span class="text-xs font-mono font-medium text-foreground capitalize px-2 py-0.5 rounded bg-muted border border-border">{thinkingEffort}</span>
          </div>
          <div class="relative h-6 flex items-center" role="group" aria-label="Thinking effort slider">
            <div class="absolute inset-x-0 top-1/2 -translate-y-1/2 h-2 rounded-full bg-muted border border-border"></div>
            <div class="absolute top-1/2 -translate-y-1/2 h-2 rounded-full bg-primary left-0 transition-all" style="width: {thoughtLevels.length > 1 ? thinkingIdx / (thoughtLevels.length - 1) * 100 : 0}%"></div>
            {#each thoughtLevels as level, i}
              <button
                onclick={() => setThinkingLevel(level.value)}
                class="absolute top-1/2 -translate-y-1/2 -translate-x-1/2 size-6 flex items-center justify-center cursor-pointer z-10"
                style="left: {thoughtLevels.length > 1 ? i / (thoughtLevels.length - 1) * 100 : 0}%"
                title={level.name}
              >
                <span class="size-2.5 rounded-full transition-all {i <= thinkingIdx ? 'bg-primary' : 'bg-muted-foreground/30'} {i === thinkingIdx ? 'size-4 bg-primary ring-4 ring-background shadow-md' : ''}"></span>
              </button>
            {/each}
          </div>
          <div class="flex items-center justify-between px-0.5">
            {#each thoughtLevels as level, i}
              <button
                onclick={() => setThinkingLevel(level.value)}
                class="text-[10px] font-mono capitalize cursor-pointer transition-colors {i === thinkingIdx ? 'text-foreground font-semibold' : 'text-muted-foreground/60 hover:text-muted-foreground'}"
              >{level.name}</button>
            {/each}
          </div>
        </div>
        {/if}

        <!-- 5. Tools & Extensions Section -->
        <div id="tools-permissions-section" class="space-y-4 pt-4 border-t border-border">
          <div class="flex items-center justify-between">
            <div class="flex items-center gap-2">
              <Wrench class="size-3.5 text-primary" />
              <span class="text-xs font-semibold text-muted-foreground uppercase tracking-wider font-mono">Tools & Permissions</span>
            </div>
            <button
              type="button"
              onclick={() => activeSession && store.refreshSessionTools(activeSession.id, true)}
              disabled={toolsState?.loading}
              class="p-1 rounded-md text-muted-foreground hover:text-foreground hover:bg-muted transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed"
              title="Refresh ACP tools"
            >
              <RefreshCw class="size-3.5 {toolsState?.loading ? 'animate-spin' : ''}" />
            </button>
          </div>

          {#if toolsState?.lastError}
            <div class="flex items-start gap-2 p-2.5 rounded-xl bg-destructive/10 border border-destructive/30 text-[11px] text-destructive">
              <AlertCircle class="size-3.5 shrink-0 mt-0.5" />
              <span class="break-words">{toolsState.lastError}</span>
            </div>
          {/if}

          {#if toolsState?.discovered && !toolsState?.supportsDynamicExtensions}
            <div class="text-[11px] text-muted-foreground bg-muted/40 border border-border/60 rounded-xl px-3 py-2">
              Dynamic tool controls are not exposed by this ACP agent.
            </div>
          {/if}

          {#if toolsState?.loading && extensions.length === 0}
            <div class="flex items-center gap-2 py-4 justify-center text-xs text-muted-foreground">
              <Loader2 class="size-4 animate-spin" />
              <span>Loading ACP tools...</span>
            </div>
          {:else if toolsState?.discovered && extensions.length === 0}
            <div class="text-xs text-muted-foreground text-center py-4">
              No tools exposed by this ACP agent.
            </div>
          {:else if !toolsState?.discovered && !toolsState?.loading && extensions.length === 0}
            <div class="text-xs text-muted-foreground text-center py-4">
              Connect or refresh to load ACP tools.
            </div>
          {:else}
            <div class="space-y-4">
              {#each groupedSidebarExtensions() as group}
                <div class="space-y-2">
                  <div class="text-[10px] font-bold text-muted-foreground/70 uppercase tracking-wider px-1 font-mono">
                    {group.header}
                  </div>
                  <div class="space-y-2">
                    {#each group.items as ext (ext.id)}
                      {@const ExtIcon = getExtensionIcon(ext)}
                      {@const canToggle = !!toolsState?.supportsDynamicExtensions && !!ext.rawConfig}
                      {@const isToggling = !!togglingExtIds[ext.id]}
                      {@const parentPerm = deriveParentPermission(ext)}
                      {@const hasMultipleTools = ext.tools.length > 1}
                      {@const isExpanded = !!expandedExtIds[ext.id] || (hasMultipleTools && parentPerm === 'per_tool')}
                      <div
                        id={getExtensionDomId(ext.id)}
                        class="p-3 rounded-xl bg-card border shadow-2xs space-y-2.5 transition-all duration-300 {highlightedExtId === ext.id ? 'border-primary ring-2 ring-primary/30 bg-primary/5' : 'border-border/80'}"
                      >
                        <div class="flex items-start justify-between gap-3">
                          <button
                            type="button"
                            onclick={() => { expandedExtIds[ext.id] = !expandedExtIds[ext.id]; }}
                            class="flex items-start gap-2.5 min-w-0 flex-1 text-left cursor-pointer group/extheader"
                            title={ext.description || ext.displayName}
                          >
                            <div class="size-6 rounded-lg bg-muted/70 border border-border/60 flex items-center justify-center shrink-0 mt-0.5">
                              <ExtIcon class="size-3.5 text-muted-foreground" />
                            </div>
                            <div class="flex flex-col min-w-0 flex-1">
                              <span class="text-xs font-semibold text-foreground truncate group-hover/extheader:text-primary transition-colors">{ext.displayName}</span>
                              {#if ext.description}
                                <span
                                  class="text-[10px] text-muted-foreground {isExpanded ? 'whitespace-normal break-words' : 'line-clamp-2'}"
                                  title={ext.description}
                                >
                                  {ext.description}
                                </span>
                              {/if}
                              {#if ext.loadError}
                                <span class="text-[10px] text-destructive mt-0.5 break-words">{ext.loadError}</span>
                              {/if}
                            </div>
                          </button>

                          {#if canToggle}
                            <button
                              type="button"
                              onclick={() => handleToggleExtension(ext)}
                              disabled={isToggling}
                              class="relative inline-flex h-5 w-9 shrink-0 mt-0.5 cursor-pointer rounded-full border-2 border-transparent transition-colors duration-200 ease-in-out focus:outline-none disabled:opacity-60 disabled:cursor-not-allowed {ext.activeInSession ? 'bg-primary' : 'bg-muted'}"
                              role="switch"
                              aria-checked={ext.activeInSession}
                              aria-busy={isToggling}
                              title={ext.activeInSession ? 'Active in this session (click to disable)' : 'Inactive in this session (click to enable)'}
                            >
                              <span
                                class="pointer-events-none inline-flex h-4 w-4 items-center justify-center transform rounded-full bg-background shadow-xs ring-0 transition duration-200 ease-in-out {ext.activeInSession ? 'translate-x-4' : 'translate-x-0'}"
                              >
                                {#if isToggling}
                                  <Loader2 class="size-2.5 animate-spin text-muted-foreground" />
                                {/if}
                              </span>
                            </button>
                          {/if}
                        </div>

                        {#if ext.activeInSession && ext.tools.length > 0 && toolsState?.supportsDynamicExtensions}
                          {#if hasMultipleTools}
                            <div class="flex items-center justify-between gap-2 pt-2 border-t border-border/40">
                              <button
                                type="button"
                                onclick={() => { expandedExtIds[ext.id] = !isExpanded; }}
                                class="flex items-center gap-1.5 text-[11px] font-mono text-muted-foreground hover:text-foreground transition-colors cursor-pointer"
                              >
                                <ChevronDown class="size-3.5 transition-transform {isExpanded ? 'rotate-0' : '-rotate-90'}" />
                                <span>{ext.tools.length} tools</span>
                              </button>

                              <div class="w-28 shrink-0">
                                <Select.Root
                                  type="single"
                                  value={parentPerm}
                                  onValueChange={(v) => handleParentPermissionChange(ext, v)}
                                >
                                  <Select.Trigger class="h-7 text-[11px] font-mono bg-muted/60 hover:bg-muted border-border/80 px-2.5 py-0 flex items-center justify-between w-full">
                                    <span class="capitalize">
                                      {parentPerm === 'per_tool' ? 'Per Tool' : parentPerm}
                                    </span>
                                  </Select.Trigger>
                                  <Select.Content class="bg-popover border-border text-popover-foreground z-50">
                                    <Select.Item value="per_tool" class="text-xs font-mono cursor-pointer">Per Tool</Select.Item>
                                    <Select.Item value="off" class="text-xs font-mono cursor-pointer">Off</Select.Item>
                                    <Select.Item value="ask" class="text-xs font-mono cursor-pointer">Ask</Select.Item>
                                    <Select.Item value="allow" class="text-xs font-mono cursor-pointer">Allow</Select.Item>
                                  </Select.Content>
                                </Select.Root>
                              </div>
                            </div>

                            {#if isExpanded}
                              <div class="pt-1 space-y-1.5 pl-1">
                                {#each ext.tools as tool (tool.name)}
                                  <div class="flex items-start justify-between gap-2 py-1 px-2 hover:bg-muted/40 rounded-lg">
                                    <div class="flex flex-col min-w-0 flex-1">
                                      <span
                                        class="text-[11px] text-foreground/85 font-mono truncate"
                                        title={tool.description || tool.name}
                                      >
                                        {tool.displayName}
                                      </span>
                                      {#if tool.description}
                                        <span
                                          class="text-[10px] text-muted-foreground/80 line-clamp-1"
                                          title={tool.description}
                                        >
                                          {tool.description}
                                        </span>
                                      {/if}
                                    </div>
                                    <div class="w-24 shrink-0">
                                      <Select.Root
                                        type="single"
                                        value={tool.permission}
                                        onValueChange={(v) => handleSubToolPermissionChange(tool.name, v)}
                                      >
                                        <Select.Trigger class="h-6 text-[10px] font-mono bg-background border-border/70 px-2 py-0 flex items-center justify-between w-full">
                                          <span class="capitalize">{tool.permission}</span>
                                        </Select.Trigger>
                                        <Select.Content class="bg-popover border-border text-popover-foreground z-50">
                                          <Select.Item value="off" class="text-[11px] font-mono cursor-pointer">Off</Select.Item>
                                          <Select.Item value="ask" class="text-[11px] font-mono cursor-pointer">Ask</Select.Item>
                                          <Select.Item value="allow" class="text-[11px] font-mono cursor-pointer">Allow</Select.Item>
                                        </Select.Content>
                                      </Select.Root>
                                    </div>
                                  </div>
                                {/each}
                              </div>
                            {/if}
                          {:else}
                            <div class="flex items-center justify-between gap-2 pt-2 border-t border-border/40">
                              <span class="text-[11px] font-mono text-muted-foreground">Permission</span>
                              <div class="w-28 shrink-0">
                                <Select.Root
                                  type="single"
                                  value={parentPerm}
                                  onValueChange={(v) => handleParentPermissionChange(ext, v)}
                                >
                                  <Select.Trigger class="h-7 text-[11px] font-mono bg-muted/60 hover:bg-muted border-border/80 px-2.5 py-0 flex items-center justify-between w-full">
                                    <span class="capitalize">{parentPerm}</span>
                                  </Select.Trigger>
                                  <Select.Content class="bg-popover border-border text-popover-foreground z-50">
                                    <Select.Item value="off" class="text-xs font-mono cursor-pointer">Off</Select.Item>
                                    <Select.Item value="ask" class="text-xs font-mono cursor-pointer">Ask</Select.Item>
                                    <Select.Item value="allow" class="text-xs font-mono cursor-pointer">Allow</Select.Item>
                                  </Select.Content>
                                </Select.Root>
                              </div>
                            </div>
                          {/if}
                        {/if}
                      </div>
                    {/each}
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </div>
      </div>
    </aside>
  {/if}
</div>

{#snippet promptWindow()}
  <InputGroup.Root class="@container/prompt !opacity-100 bg-card border border-border focus-within:border-foreground/40 rounded-[24px] shadow-sm hover:shadow-md focus-within:shadow-xl transition-all duration-200 p-3.5 flex flex-col gap-3 relative group/prompt">
    <!-- Autocomplete Popover for / Slash Commands (Grouped Sections, compact max-h-[190px]) -->
    {#if isSlashMenuOpen && flatSlashCommands().length > 0}
      <div class="absolute bottom-full left-3 mb-2 w-[320px] bg-popover border border-border text-popover-foreground rounded-2xl shadow-2xl z-50 overflow-hidden flex flex-col p-1.5 animate-in fade-in duration-100 max-h-[190px] overflow-y-auto">
        {#each groupedSlashCommands() as cat}
          <div class="flex flex-col gap-0.5 mb-1">
            <div class="text-[9px] font-semibold text-muted-foreground uppercase tracking-wider px-2 py-0.5 font-mono">
              {cat.group}
            </div>
            {#each cat.items as cmd}
              {@const globalIdx = flatSlashCommands().findIndex(c => c.id === cmd.id)}
              <button
                onclick={() => selectSlashCommand(cmd)}
                data-menu-selected={globalIdx === menuSelectedIndex ? 'true' : undefined}
                class="flex items-center gap-2.5 px-2.5 py-1.5 rounded-xl text-xs text-left transition-all cursor-pointer {globalIdx === menuSelectedIndex ? 'bg-accent text-accent-foreground' : 'hover:bg-accent/60 text-foreground/80'}"
              >
                <div class="size-6 rounded-lg bg-muted flex items-center justify-center shrink-0 border border-border/40">
                  <cmd.icon class="size-3.5 text-primary shrink-0" />
                </div>
                <div class="flex flex-col min-w-0 flex-1">
                  <span class="font-mono font-semibold text-foreground text-[11px]">{cmd.name}</span>
                  <span class="text-[10px] text-muted-foreground truncate">{cmd.desc}</span>
                </div>
              </button>
            {/each}
          </div>
        {/each}
      </div>
    {/if}

    <!-- Autocomplete Popover for @ File Mentions (Compact max-h-[190px]) -->
    {#if isAtMenuOpen && filteredFileMentions().length > 0}
      <div class="absolute bottom-full left-3 mb-2 w-[320px] bg-popover border border-border text-popover-foreground rounded-2xl shadow-2xl z-50 overflow-hidden flex flex-col p-1.5 animate-in fade-in duration-100 max-h-[190px] overflow-y-auto">
        <div class="text-[9px] font-semibold text-muted-foreground uppercase tracking-wider px-2 py-0.5 font-mono border-b border-border/40 mb-1 flex items-center justify-between">
          <span>Files</span>
          <span class="font-mono text-[9px]">{filteredFileMentions().length} files</span>
        </div>
        {#each filteredFileMentions() as file, i (file.path)}
          <button
            onclick={() => selectFileMention(file)}
            data-menu-selected={i === menuSelectedIndex ? 'true' : undefined}
            class="flex items-center gap-2.5 px-2.5 py-1.5 rounded-xl text-xs text-left transition-all cursor-pointer {i === menuSelectedIndex ? 'bg-accent text-accent-foreground' : 'hover:bg-accent/60 text-foreground/80'}"
          >
            <div class="size-6 rounded-lg bg-muted flex items-center justify-center shrink-0 border border-border/40">
              <file.icon class="size-3.5 text-primary shrink-0" />
            </div>
            <div class="flex flex-col min-w-0 flex-1">
              <span class="font-mono font-semibold text-foreground text-[11px] truncate">@{file.name}</span>
              <span class="text-[10px] text-muted-foreground truncate">{file.desc}</span>
            </div>
          </button>
        {/each}
      </div>
    {/if}

    <!-- Native contenteditable rich prompt editor -->
    <div class="relative w-full min-h-[36px]">
      {#if !promptText || !promptText.trim()}
        <span class="absolute left-3 top-1 text-muted-foreground/60 pointer-events-none text-sm select-none">
          Ask, Search or Chat...
        </span>
      {/if}
      <div
        bind:this={editorRef}
        contenteditable="true"
        role="textbox"
        tabindex="0"
        oninput={handleEditorInput}
        onkeyup={saveEditorSelection}
        onmouseup={saveEditorSelection}
        onkeydown={handleKeyDown}
        class="w-full !bg-transparent border-none outline-none text-sm text-foreground py-1 px-3 min-h-[36px] max-h-[200px] overflow-y-auto leading-relaxed select-text font-sans focus:outline-none focus:ring-0 [&:focus]:outline-none"
        style="outline: none;"
      ></div>
    </div>

    <!-- Input bar tools -->
    <InputGroup.Addon align="block-end" class="flex items-center justify-between gap-1.5 pt-1 border-t border-border/40 min-w-0 relative">
      <!-- Left aligned controls: Model Selector -->
      <div class="flex items-center gap-2 flex-1 min-w-0">
        <!-- Model Selection & Quick Switcher Container -->
        <div class="relative model-picker-container min-w-0">
          {#if keybindingStore.isCtrlPressed}
            <div class="absolute -top-7 left-1/2 -translate-x-1/2 z-50 pointer-events-none animate-in fade-in zoom-in-95 duration-100">
              <Kbd.Group>
                <Kbd.Root>Ctrl</Kbd.Root>
                <Kbd.Root>M</Kbd.Root>
              </Kbd.Group>
            </div>
          {/if}
          <button
            onclick={(e) => togglePopover('model', e)}
            class="flex items-center gap-2 h-8 px-2.5 @max-[600px]/prompt:px-2 max-w-full bg-card hover:bg-muted border border-border/80 rounded-xl text-xs text-foreground font-medium transition-all cursor-pointer shadow-2xs"
            title="Select Model or Open Configuration (Ctrl+M)"
          >
            <span class="size-4 rounded-md bg-muted flex items-center justify-center text-[9px] font-mono border border-border/50 shrink-0 text-foreground font-bold">
              {#if selectedModel?.provider.includes('Google')}G{:else if selectedModel?.provider.includes('Anthropic')}A{:else if selectedModel?.provider.includes('Meta')}M{:else if selectedModel?.provider.includes('LMStudio')}LM{:else}L{/if}
            </span>
            <span class="@max-[600px]/prompt:hidden truncate max-w-[140px]">{selectedModel?.name || selectedModel?.id}</span>
            <ChevronDown class="@max-[600px]/prompt:hidden size-3.5 text-muted-foreground shrink-0" />
          </button>

          <!-- Quick Switcher Popover -->
          {#if isModelMenuOpen}
            <div
              class="absolute bottom-full left-1/2 -translate-x-1/2 @max-[600px]/prompt:left-0 @max-[600px]/prompt:translate-x-0 mb-2 w-[300px] bg-popover border border-border text-popover-foreground rounded-xl shadow-2xl z-50 overflow-hidden flex flex-col p-0 animate-in fade-in duration-150"
            >
              <!-- Search box -->
              <div class="p-2 border-b border-border flex items-center gap-2">
                <Search class="size-3.5 text-muted-foreground shrink-0" />
                <input
                  type="text"
                  use:focusInput
                  placeholder="Quick search models..."
                  class="w-full bg-transparent border-none outline-none text-xs text-foreground placeholder-muted-foreground/60 py-0.5"
                  bind:value={searchQuery}
                  onclick={(e) => e.stopPropagation()}
                />
              </div>

              <!-- Compact Model List -->
              <div class="max-h-[220px] overflow-y-auto p-1.5 flex flex-col gap-2 scrollbar-thin">
                {#each groupedModels() as group}
                  <div class="flex flex-col gap-0.5">
                    <div class="text-[9px] font-semibold text-muted-foreground uppercase tracking-wider px-2 py-0.5 font-mono">
                      {group.header}
                    </div>
                    {#each group.models as model, mIdx}
                      <button
                        onclick={() => { selectModel(model.id); isModelMenuOpen = false; }}
                        class="w-full flex items-center justify-between px-2.5 py-1.5 rounded-lg text-xs text-left hover:bg-accent hover:text-accent-foreground transition-all cursor-pointer {model.id === activeSession?.selectedModelId ? 'bg-accent text-accent-foreground font-medium border border-border' : 'text-foreground/80'}"
                      >
                        <div class="flex items-center gap-2 min-w-0">
                          <span class="size-4 rounded bg-muted flex items-center justify-center text-[9px] font-mono border border-border shrink-0">
                            {#if model.provider.includes('Google')}G{:else if model.provider.includes('Anthropic')}A{:else if model.provider.includes('Meta')}M{:else if model.provider.includes('LMStudio')}LM{:else}L{/if}
                          </span>
                          <span class="truncate">{model.name}</span>
                        </div>
                        <div class="flex items-center gap-1">
                          {#if keybindingStore.isCtrlPressed && mIdx < 9}
                            <Kbd.Root>{mIdx + 1}</Kbd.Root>
                          {/if}
                          <span
                            onclick={(e) => toggleFavorite(e, model.id)}
                            onkeydown={(e) => { if (e.key === 'Enter' || e.key === ' ') toggleFavorite(e, model.id); }}
                            role="button"
                            tabindex="0"
                            class="p-1 hover:text-yellow-400 text-muted-foreground/50 transition-colors cursor-pointer"
                          >
                            <Star class="size-3 {favoriteModelIds.includes(model.id) ? 'fill-yellow-400 text-yellow-400' : ''}" />
                          </span>
                          {#if model.id === activeSession?.selectedModelId}
                            <Check class="size-3.5 text-emerald-400 shrink-0" />
                          {/if}
                        </div>
                      </button>
                    {/each}
                  </div>
                {/each}
              </div>

              <!-- Bottom More Options Button -->
              <button
                onclick={(e) => { e.stopPropagation(); isModelMenuOpen = false; isSettingsPanelOpen = true; }}
                class="w-full p-2.5 bg-muted/60 hover:bg-muted border-t border-border flex items-center justify-between text-xs font-medium text-foreground transition-all cursor-pointer group"
              >
                <div class="flex items-center gap-2">
                  <SlidersHorizontal class="size-3.5 text-primary group-hover:rotate-90 transition-transform" />
                  <span>More Options...</span>
                </div>
                <div class="flex items-center gap-1.5">
                  {#if keybindingStore.isCtrlPressed}
                    <Kbd.Root>C</Kbd.Root>
                  {/if}
                  <ChevronRight class="size-3.5 text-muted-foreground group-hover:translate-x-0.5 transition-transform" />
                </div>
              </button>
            </div>
          {/if}
        </div>

        <!-- Agent Mode & Options Container -->
        {#if modeConfig && (modeConfig.modes.length > 0 || (isThinkingSupported && thoughtLevels.length > 1))}
          {@const CurrentModeIcon = getModeIcon(modeConfig.currentModeId)}
          <div class="relative mode-picker-container">
            {#if keybindingStore.isCtrlPressed}
              <div class="absolute -top-7 left-1/2 -translate-x-1/2 z-50 pointer-events-none animate-in fade-in zoom-in-95 duration-100">
                <Kbd.Group>
                  <Kbd.Root>Ctrl</Kbd.Root>
                  <Kbd.Root>A</Kbd.Root>
                </Kbd.Group>
              </div>
            {/if}
            <button
              onclick={(e) => togglePopover('mode', e)}
              class="flex items-center gap-1.5 h-8 px-2.5 @max-[600px]/prompt:px-2 bg-card hover:bg-muted border border-border/80 rounded-xl text-xs text-foreground font-medium transition-all cursor-pointer shadow-2xs"
              title="Select Agent Mode & Thinking Budget (Ctrl+A)"
            >
              <CurrentModeIcon class="size-3.5 text-primary shrink-0" />
              <span class="@max-[600px]/prompt:hidden truncate max-w-[110px]">{formatModeLabel(currentMode?.name || modeConfig.currentModeId)}</span>
              <ChevronDown class="@max-[600px]/prompt:hidden size-3 text-muted-foreground shrink-0" />
            </button>

            <!-- Mode & Thinking Level Popover -->
            {#if isModeMenuOpen}
              <div
                class="absolute bottom-full left-1/2 -translate-x-1/2 @max-[600px]/prompt:left-0 @max-[600px]/prompt:translate-x-0 mb-2 w-[280px] bg-popover border border-border text-popover-foreground rounded-xl shadow-2xl z-50 overflow-hidden flex flex-col p-0 animate-in fade-in duration-150"
              >
                <div class="p-3 flex flex-col gap-3">
                  <!-- Modes Header & Grid -->
                  {#if modeConfig && modeConfig.modes.length > 0}
                    <div class="space-y-1.5">
                      <div class="text-[10px] font-semibold text-muted-foreground uppercase tracking-wider font-mono flex items-center justify-between">
                        <span>Agent Mode</span>
                        {#if keybindingStore.isCtrlPressed}
                          <span class="text-[9px] text-muted-foreground/60 font-normal">[1-9]</span>
                        {/if}
                      </div>
                      <div class="grid grid-cols-1 gap-1">
                        {#each modeConfig.modes as m, mIdx}
                          {@const ModeItemIcon = getModeIcon(m.id)}
                          <button
                            onclick={() => { if (activeSession) store.setMode(activeSession.id, m.id); isModeMenuOpen = false; }}
                            class="w-full flex items-center justify-between px-2.5 py-1.5 rounded-lg text-xs text-left transition-all cursor-pointer border {m.id === modeConfig.currentModeId ? 'bg-primary/10 border-primary text-foreground font-medium shadow-xs' : 'bg-muted/30 border-transparent hover:bg-muted/70 text-foreground/80'}"
                          >
                            <div class="flex items-start gap-2 min-w-0">
                              <ModeItemIcon class="size-3.5 text-muted-foreground shrink-0 mt-0.5" />
                              <div class="flex flex-col min-w-0">
                                <span class="truncate font-medium">{formatModeLabel(m.name)}</span>
                                {#if m.description}
                                  <span class="text-[10px] text-muted-foreground/70 truncate">{m.description}</span>
                                {/if}
                              </div>
                            </div>
                            <div class="flex items-center gap-1 shrink-0 ml-2">
                              {#if keybindingStore.isCtrlPressed && mIdx < 9}
                                <Kbd.Root>{mIdx + 1}</Kbd.Root>
                              {/if}
                              {#if m.id === modeConfig.currentModeId}
                                <Check class="size-3.5 text-emerald-400 shrink-0" />
                              {/if}
                            </div>
                          </button>
                        {/each}
                      </div>
                    </div>
                  {/if}

                  <!-- Thinking Budget Section -->
                  {#if isThinkingSupported && thoughtLevels.length > 1}
                    <div class="space-y-2 pt-2 border-t border-border">
                      <div class="flex items-center justify-between">
                        <span class="text-[10px] font-semibold text-muted-foreground uppercase tracking-wider font-mono">Thinking Budget</span>
                        <span class="text-[10px] font-mono capitalize px-1.5 py-0.5 rounded bg-muted border border-border">{thinkingEffort}</span>
                      </div>
                      <div class="grid grid-cols-3 gap-1">
                        {#each thoughtLevels as level}
                          <button
                            onclick={() => { setThinkingLevel(level.value); isModeMenuOpen = false; }}
                            class="px-2 py-1 rounded-lg text-[10px] font-mono capitalize transition-all cursor-pointer border text-center flex items-center justify-center gap-1 {level.value === thinkingEffort ? 'bg-primary/10 border-primary text-foreground font-semibold shadow-xs' : 'bg-muted/30 border-transparent hover:bg-muted/70 text-muted-foreground'}"
                          >
                            <span>{level.name}</span>
                            {#if keybindingStore.isCtrlPressed}
                              <Kbd.Root class="h-4 px-1 text-[9px]">{level.name[0].toUpperCase()}</Kbd.Root>
                            {/if}
                          </button>
                        {/each}
                      </div>
                    </div>
                  {/if}
                </div>

                <!-- Bottom More Options Button -->
                <button
                  onclick={(e) => { e.stopPropagation(); isModeMenuOpen = false; isSettingsPanelOpen = true; }}
                  class="w-full p-2.5 bg-muted/60 hover:bg-muted border-t border-border flex items-center justify-between text-xs font-medium text-foreground transition-all cursor-pointer group"
                >
                  <div class="flex items-center gap-2">
                    <SlidersHorizontal class="size-3.5 text-primary group-hover:rotate-90 transition-transform" />
                    <span>More Options...</span>
                  </div>
                  <div class="flex items-center gap-1.5">
                    {#if keybindingStore.isCtrlPressed}
                      <Kbd.Root>C</Kbd.Root>
                    {/if}
                    <ChevronRight class="size-3.5 text-muted-foreground group-hover:translate-x-0.5 transition-transform" />
                  </div>
                </button>
              </div>
            {/if}
          </div>
        {/if}
      </div>

      <!-- CENTER: Big Voice Input Mic Button -->
      <div class="flex items-center justify-center shrink-0 px-1.5 z-10 relative">
        {#if keybindingStore.isCtrlPressed}
          <div class="absolute -top-7 left-1/2 -translate-x-1/2 z-50 pointer-events-none animate-in fade-in zoom-in-95 duration-100">
            <Kbd.Group>
              <Kbd.Root>Ctrl</Kbd.Root>
              <Kbd.Root>R</Kbd.Root>
            </Kbd.Group>
          </div>
        {/if}
        {#if !isRecording}
          <button
            onclick={toggleVoiceRecording}
            class="size-11 rounded-full bg-primary text-primary-foreground hover:bg-primary/90 shadow-md hover:shadow-lg hover:scale-105 active:scale-95 transition-all duration-200 cursor-pointer flex items-center justify-center font-bold group/voicebtn {promptText.trim() ? 'opacity-50 hover:opacity-100' : 'opacity-100'}"
            title="Start Voice Recording (Ctrl+R)"
          >
            <Mic class="size-5 stroke-[2.5] transition-transform group-hover/voicebtn:scale-110" />
          </button>
        {:else}
          <div class="h-11 px-3.5 rounded-full bg-primary text-primary-foreground shadow-xl flex items-center justify-between gap-2.5 animate-in fade-in zoom-in-95 duration-150 w-36">
            <div class="flex items-center gap-1 h-5 flex-1 justify-center overflow-hidden">
              {#each recordingBarHeights as height, i (i)}
                <span
                  class="w-1 bg-primary-foreground/90 rounded-full transition-all duration-100 shrink-0"
                  style="height: {Math.min(height, 18)}px;"
                ></span>
              {/each}
            </div>
            <button
              onclick={stopVoiceRecording}
              class="size-6 rounded-full hover:bg-primary-foreground/20 text-primary-foreground/90 hover:text-primary-foreground flex items-center justify-center transition-colors shrink-0 cursor-pointer"
              title="Stop Recording"
            >
              <X class="size-4" />
            </button>
          </div>
        {/if}
      </div>

      <!-- Right aligned controls -->
      <div class="flex items-center gap-1 min-w-0 flex-1 justify-end">
        <!-- Tools Extensions Popover -->
        <div class="relative tools-picker-container">
          {#if keybindingStore.isCtrlPressed}
            <div class="absolute -top-7 right-1/2 translate-x-1/2 z-50 pointer-events-none animate-in fade-in zoom-in-95 duration-100">
              <Kbd.Group>
                <Kbd.Root>Ctrl</Kbd.Root>
                <Kbd.Root>T</Kbd.Root>
              </Kbd.Group>
            </div>
          {/if}
          <button
            onclick={(e) => togglePopover('tools', e)}
            class="flex items-center gap-1.5 px-2.5 @max-[600px]/prompt:px-2 bg-card hover:bg-muted border border-border/80 rounded-xl text-xs font-mono text-foreground/80 transition-all cursor-pointer h-8 shadow-2xs"
            title="Session Extensions & Tool Permissions (Ctrl+T)"
          >
            <Wrench class="size-3.5 text-gray-400" />
            <span class="@max-[600px]/prompt:hidden">{totalActiveToolsCount()}</span>
          </button>

          {#if isToolsMenuOpen}
            <div class="absolute bottom-full right-1/2 translate-x-1/2 @max-[600px]/prompt:right-0 @max-[600px]/prompt:translate-x-0 mb-2 w-[320px] bg-popover border border-border text-popover-foreground rounded-xl shadow-2xl z-50 overflow-hidden flex flex-col animate-in fade-in duration-150">
              <div class="p-2 border-b border-border flex items-center gap-2">
                <Search class="size-4 text-gray-500 shrink-0" />
                <input
                  type="text"
                  placeholder="Search tools..."
                  class="w-full bg-transparent border-none outline-none text-xs text-foreground placeholder-muted-foreground/60 py-1"
                  bind:value={toolsSearchQuery}
                  onclick={(e) => e.stopPropagation()}
                />
                <button
                  type="button"
                  onclick={(e) => {
                    e.stopPropagation();
                    if (activeSession) store.refreshSessionTools(activeSession.id, true);
                  }}
                  disabled={toolsState?.loading}
                  class="p-1 rounded-md text-muted-foreground hover:text-foreground hover:bg-muted transition-colors cursor-pointer shrink-0 disabled:opacity-50 disabled:cursor-not-allowed"
                  title="Refresh ACP tools"
                >
                  <RefreshCw class="size-3.5 {toolsState?.loading ? 'animate-spin' : ''}" />
                </button>
              </div>
              <div class="max-h-[280px] overflow-y-auto p-1.5 flex flex-col gap-3">
                {#if toolsState?.lastError}
                  <div class="flex items-start gap-2 mx-1 mt-1 p-2 rounded-lg bg-destructive/10 border border-destructive/30 text-[11px] text-destructive">
                    <AlertCircle class="size-3.5 shrink-0 mt-0.5" />
                    <span class="break-words">{toolsState.lastError}</span>
                  </div>
                {/if}

                {#if toolsState?.loading && extensions.length === 0}
                  <div class="flex items-center justify-center gap-2 py-6 text-xs text-muted-foreground">
                    <Loader2 class="size-4 animate-spin" />
                    <span>Loading ACP tools...</span>
                  </div>
                {:else if toolsState?.discovered && extensions.length === 0}
                  <div class="text-xs text-muted-foreground text-center py-6 px-3">
                    No tools exposed by this ACP agent.
                  </div>
                {:else if !toolsState?.discovered && !toolsState?.loading && extensions.length === 0}
                  <div class="text-xs text-muted-foreground text-center py-6 px-3">
                    Connect or refresh to load ACP tools.
                  </div>
                {:else}
                  {#each groupedExtensions() as group}
                    <div class="flex flex-col gap-0.5">
                      <div class="text-[9px] font-semibold text-muted-foreground uppercase tracking-wider px-2.5 py-1 font-mono">
                        {group.header}
                      </div>
                      {#each group.items as ext (ext.id)}
                        {@const ExtIcon = getExtensionIcon(ext)}
                        {@const canToggle = !!toolsState?.supportsDynamicExtensions && !!ext.rawConfig}
                        {@const isToggling = !!togglingExtIds[ext.id]}
                        <div
                          class="w-full flex items-center justify-between gap-2 px-2.5 py-1.5 rounded-lg text-xs hover:bg-accent hover:text-accent-foreground transition-all"
                        >
                          <button
                            type="button"
                            onclick={(e) => openToolsSettings(e, ext)}
                            class="flex items-center gap-2 min-w-0 flex-1 text-left cursor-pointer"
                            title={ext.description ? `${ext.description} — Click to inspect` : 'Click to inspect in settings'}
                          >
                            <div class="size-5 rounded-md bg-muted/70 border border-border/60 flex items-center justify-center shrink-0">
                              <ExtIcon class="size-3 text-muted-foreground" />
                            </div>
                            <div class="flex flex-col min-w-0 flex-1">
                              <span class="truncate text-foreground font-medium">{ext.displayName}</span>
                              {#if ext.activeInSession && ext.tools.length > 1}
                                <span class="text-[10px] text-muted-foreground font-mono">{ext.tools.length} tools</span>
                              {:else if ext.description}
                                <span class="text-[10px] text-muted-foreground truncate" title={ext.description}>{ext.description}</span>
                              {/if}
                              {#if ext.loadError}
                                <span class="text-[10px] text-destructive truncate" title={ext.loadError}>{ext.loadError}</span>
                              {/if}
                            </div>
                          </button>
                          <button
                            type="button"
                            onclick={(e) => {
                              e.stopPropagation();
                              handleToggleExtension(ext);
                            }}
                            disabled={!canToggle || isToggling}
                            class="relative inline-flex h-5 w-9 shrink-0 rounded-full border-2 border-transparent transition-colors duration-200 ease-in-out focus:outline-none {canToggle ? 'cursor-pointer' : 'cursor-not-allowed opacity-40'} {isToggling ? 'opacity-60 cursor-not-allowed' : ''} {ext.activeInSession ? 'bg-primary' : 'bg-muted'}"
                            role="switch"
                            aria-checked={ext.activeInSession}
                            aria-busy={isToggling}
                            title={!canToggle ? 'Not toggleable for this ACP agent' : ext.activeInSession ? 'Active in this session (click to disable)' : 'Inactive in this session (click to enable)'}
                          >
                            <span
                              class="pointer-events-none inline-flex h-4 w-4 items-center justify-center transform rounded-full bg-background shadow-xs ring-0 transition duration-200 ease-in-out {ext.activeInSession ? 'translate-x-4' : 'translate-x-0'}"
                            >
                              {#if isToggling}
                                <Loader2 class="size-2.5 animate-spin text-muted-foreground" />
                              {/if}
                            </span>
                          </button>
                        </div>
                      {/each}
                    </div>
                  {/each}
                {/if}
              </div>

              <!-- Bottom More Options Button -->
              <button
                onclick={openToolsSettings}
                class="w-full p-2.5 bg-muted/60 hover:bg-muted border-t border-border flex items-center justify-between text-xs font-medium text-foreground transition-all cursor-pointer group"
              >
                <div class="flex items-center gap-2">
                  <SlidersHorizontal class="size-3.5 text-primary group-hover:rotate-90 transition-transform" />
                  <span>More Options...</span>
                </div>
                <div class="flex items-center gap-1.5">
                  {#if keybindingStore.isCtrlPressed}
                    <Kbd.Root>C</Kbd.Root>
                  {/if}
                  <ChevronRight class="size-3.5 text-muted-foreground group-hover:translate-x-0.5 transition-transform" />
                </div>
              </button>
            </div>
          {/if}
        </div>

        <!-- Attach Popover -->
        <div class="relative attach-picker-container">
          {#if keybindingStore.isCtrlPressed}
            <div class="absolute -top-7 right-1/2 translate-x-1/2 z-50 pointer-events-none animate-in fade-in zoom-in-95 duration-100">
              <Kbd.Group>
                <Kbd.Root>Ctrl</Kbd.Root>
                <Kbd.Root>F</Kbd.Root>
              </Kbd.Group>
            </div>
          {/if}
          <InputGroup.Button
            variant="ghost"
            class="rounded-xl size-8 flex items-center justify-center p-0 text-muted-foreground hover:text-foreground hover:bg-muted bg-transparent border-none cursor-pointer"
            onclick={toggleAttachMenu}
            title="Attach files or folders (Ctrl+F)"
          >
            <Paperclip class="size-4" />
          </InputGroup.Button>

          {#if isAttachMenuOpen}
            <div class="absolute bottom-full right-1/2 translate-x-1/2 @max-[600px]/prompt:right-0 @max-[600px]/prompt:translate-x-0 mb-2 w-[160px] bg-popover border border-border rounded-xl shadow-2xl z-50 p-1 flex flex-col gap-0.5 animate-in fade-in duration-100">
              <button onclick={handleAttachFiles} class="flex items-center justify-between w-full px-3 py-2 text-xs rounded-lg hover:bg-accent hover:text-accent-foreground text-foreground text-left transition-all">
                <div class="flex items-center gap-2.5">
                  <File class="size-3.5 text-muted-foreground" />
                  <span>Attach Files...</span>
                </div>
                {#if keybindingStore.isCtrlPressed}
                  <Kbd.Root>1</Kbd.Root>
                {/if}
              </button>
              <button onclick={handleAttachFolder} class="flex items-center justify-between w-full px-3 py-2 text-xs rounded-lg hover:bg-accent hover:text-accent-foreground text-foreground text-left transition-all">
                <div class="flex items-center gap-2.5">
                  <Folder class="size-3.5 text-muted-foreground" />
                  <span>Attach Folder...</span>
                </div>
                {#if keybindingStore.isCtrlPressed}
                  <Kbd.Root>2</Kbd.Root>
                {/if}
              </button>
            </div>
          {/if}
        </div>

        <Separator orientation="vertical" class="!h-4 bg-border" />

        <!-- Send / Stop button -->
        <div class="relative">
          {#if keybindingStore.isCtrlPressed}
            <div class="absolute -top-7 right-1/2 translate-x-1/2 z-50 pointer-events-none animate-in fade-in zoom-in-95 duration-100">
              <Kbd.Root>{isWorking ? 'Esc' : 'Enter'}</Kbd.Root>
            </div>
          {/if}
          {#if isWorking}
            <InputGroup.Button
              variant="default"
              class="rounded-xl size-8.5 h-8.5 flex items-center justify-center p-0 bg-primary text-primary-foreground hover:bg-primary/90 shadow-sm transition-all shrink-0 ml-0.5 cursor-pointer"
              onclick={handleStop}
              title="Stop Agent (Esc)"
            >
              <Square class="size-3.5 fill-current" />
              <span class="sr-only">Stop</span>
            </InputGroup.Button>
          {:else}
            <InputGroup.Button
              variant="default"
              class="rounded-xl size-8.5 h-8.5 flex items-center justify-center p-0 bg-primary text-primary-foreground hover:bg-primary/90 shadow-sm disabled:opacity-30 disabled:cursor-not-allowed transition-all shrink-0 ml-0.5"
              disabled={!promptText.trim()}
              onclick={handleSubmit}
              title="Send Message (Enter)"
            >
              <CornerDownLeft class="size-4.5 stroke-[2.2]" />
              <span class="sr-only">Send</span>
            </InputGroup.Button>
          {/if}
        </div>
      </div>
    </InputGroup.Addon>
  </InputGroup.Root>
{/snippet}

