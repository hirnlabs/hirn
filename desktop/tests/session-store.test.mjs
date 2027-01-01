import { describe, expect, test } from 'bun:test';
import fs from 'node:fs';
import { compileModule } from 'svelte/compiler';
import * as acp from '@agentclientprotocol/sdk';

Bun.plugin({
  name: 'svelte-ts',
  setup(build) {
    build.onLoad({ filter: /\.svelte\.ts$/ }, async (args) => {
      const src = await fs.promises.readFile(args.path, 'utf8');
      const transpiler = new Bun.Transpiler({ loader: 'ts' });
      const js = transpiler.transformSync(src);
      const compiled = compileModule(js, { filename: args.path, generate: 'client' });
      return { contents: compiled.js.code, loader: 'js' };
    });
  }
});

const { SessionStore } = await import('../src/lib/stores/session.svelte.ts');
const { renderMarkdown } = await import('../src/lib/utils/markdown.ts');
const { resolveAttachmentPath, parseUserMessageSegments } = await import('../src/lib/utils/attachments.ts');

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function createMockStream({ sessionId = 'test-sess-1', initDelayMs = 0, agentCapabilities, sessionMeta, handlers = {}, onMessage } = {}) {
  let controller;
  const reply = (id, result) => controller.enqueue({ jsonrpc: '2.0', id, result });
  const fail = (id, error) => controller.enqueue({ jsonrpc: '2.0', id, error });
  const notify = (method, params) => controller.enqueue({ jsonrpc: '2.0', method, params });
  const emitUpdate = (update, sid = sessionId) => notify(acp.methods.client.session.update, { sessionId: sid, update });
  const emitText = (text, sid = sessionId) => emitUpdate({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } }, sid);
  const ctx = { reply, fail, notify, emitUpdate, emitText, get controller() { return controller; } };

  const readable = new ReadableStream({ start(c) { controller = c; } });
  const writable = new WritableStream({
    write(msg) {
      if (onMessage?.(msg, ctx) === true) return;
      if (msg.method && handlers[msg.method]) return handlers[msg.method](msg, ctx);
      if (msg.method === acp.methods.agent.initialize) {
        const send = () => reply(msg.id, {
          protocolVersion: acp.PROTOCOL_VERSION,
          ...(agentCapabilities ? { agentCapabilities } : {}),
          agentInfo: { name: 'hirn', version: '1.43.0' }
        });
        return initDelayMs ? setTimeout(send, initDelayMs) : send();
      }
      if (msg.method === acp.methods.agent.session.new) {
        const send = () => reply(msg.id, { sessionId, configOptions: [], ...(sessionMeta ? { _meta: sessionMeta } : {}) });
        return initDelayMs ? setTimeout(send, initDelayMs) : send();
      }
      if (msg.method === acp.methods.agent.session.prompt) {
        return setTimeout(() => { emitText('Reply 1'); reply(msg.id, { stopReason: 'end_turn' }); }, 10);
      }
      if (msg.id !== undefined && msg.method) {
        setTimeout(() => fail(msg.id, { code: -32601, message: 'Method not found' }), 0);
      }
    }
  });

  return { readable, writable, ...ctx };
}

async function createIsolatedStore(streamFactory) {
  const store = new SessionStore();
  await sleep(30);
  store.createStreamForAgent = streamFactory;
  return store;
}

describe('SessionStore & AcpClientSession', () => {
  test('streams thoughts, normalized tool calls/updates, and text chunks through Svelte 5 proxy', async () => {
    const store = await createIsolatedStore(async () =>
      createMockStream({
        handlers: {
          [acp.methods.agent.session.prompt](msg, { emitUpdate, emitText, reply }) {
            emitUpdate({ sessionUpdate: 'usage_update', used: 100, size: 128000 });
            emitUpdate({ sessionUpdate: 'available_commands_update', availableCommands: [] });
            emitUpdate({ sessionUpdate: 'session_info_update', _meta: { hirn: { activeRunId: 'run-1' } } });

            setTimeout(() => {
              emitUpdate({ sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'First' } });
              setTimeout(() => {
                emitUpdate({ sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: ' thought' } });
                emitUpdate({
                  sessionUpdate: 'tool_call',
                  toolCallId: 'tc-1',
                  title: 'shell · echo hi',
                  rawInput: { command: 'echo hi' },
                  _meta: { hirn: { toolCall: { toolName: 'shell', extensionName: 'developer' } } }
                });
                emitUpdate({
                  sessionUpdate: 'tool_call_update',
                  toolCallId: 'tc-1',
                  status: 'completed',
                  content: [{ type: 'content', content: { type: 'text', text: 'hi\r' } }],
                  rawOutput: { stdout: 'hi\r', stderr: '', exit_code: 0 }
                });
                emitText('Hello ');
                emitText('world!');
                reply(msg.id, { stopReason: 'end_turn' });
              }, 30);
            }, 10);
          }
        }
      })
    );

    store.createSession('hirn-local', 'Proxy Test', false, false);
    const sess = store.activeSession;
    const renderLoop = setInterval(() => {
      for (const m of sess.messages) { void m.content; void m.thoughts; void m.toolCalls; }
    }, 5);

    try { await store.sendMessage(sess.id, 'run turn 1'); } finally { clearInterval(renderLoop); }

    const serialized = JSON.parse(JSON.stringify(store.activeSession.messages));
    expect(serialized).toHaveLength(2);
    expect(serialized[1]).toMatchObject({ role: 'assistant', thoughts: 'First thought', content: 'Hello world!' });
    expect(serialized[1].toolCalls).toHaveLength(1);
    expect(serialized[1].toolCalls[0]).toMatchObject({
      id: 'tc-1', name: 'shell · echo hi', arguments: { command: 'echo hi' }, status: 'completed', result: 'hi\r'
    });
  });

  test('multi-turn conversation creates separate assistant messages with distinct IDs', async () => {
    let turn = 0;
    const store = await createIsolatedStore(async () =>
      createMockStream({
        handlers: {
          [acp.methods.agent.session.prompt](msg, { emitText, reply }) {
            const current = ++turn;
            setTimeout(() => {
              emitText(current === 1 ? 'First reply' : 'Second turn reply');
              reply(msg.id, { stopReason: 'end_turn' });
            }, 10);
          }
        }
      })
    );

    store.createSession('hirn-local', 'Multi-Turn Test', false, false);
    const sess = store.activeSession;
    await store.sendMessage(sess.id, 'turn 1');
    await store.sendMessage(sess.id, 'turn 2');

    expect(sess.messages.map((m) => m.role)).toEqual(['user', 'assistant', 'user', 'assistant']);
    expect(sess.messages[1].content).toBe('First reply');
    expect(sess.messages[3].content).toBe('Second turn reply');
    expect(new Set(sess.messages.map((m) => m.id)).size).toBe(4);
  });

  test('concurrent eagerConnect and sendMessage deduplicates stream creation and succeeds', async () => {
    let streamCalls = 0;
    const store = await createIsolatedStore(async () => {
      streamCalls++;
      return createMockStream({ initDelayMs: 40 });
    });

    const created = store.createSession('hirn-local', 'Race Test', true, false);
    await store.sendMessage(created.id, 'hello during eager connect');

    expect(streamCalls).toBe(1);
    expect(store.activeSession.status).toBe('idle');
    expect(store.activeSession.messages).toHaveLength(2);
    expect(store.activeSession.messages[1].isError).toBeFalsy();
    expect(store.activeSession.messages[1].content).toBe('Reply 1');
  });

  test('createSession returns the proxied session that reflects pushed messages', async () => {
    const store = await createIsolatedStore(async () => createMockStream());
    const created = store.createSession('hirn-local', 'Returned Proxy Test', false, false);
    await store.sendMessage(created.id, 'ping');

    expect(created.messages).toHaveLength(2);
    expect(created.messages[0].content).toBe('ping');
    expect(created.messages[1].content).toBe('Reply 1');
  });

  test('trailing statusless tool_call_update preserves failed status, original name, and error', async () => {
    const store = await createIsolatedStore(async () =>
      createMockStream({
        handlers: {
          [acp.methods.agent.session.prompt](msg, { emitUpdate, reply }) {
            setTimeout(() => {
              emitUpdate({
                sessionUpdate: 'tool_call',
                toolCallId: 'tc-img',
                title: 'read image · C:\\dev\\hirn\\nope_xyz.png',
                rawInput: { source: 'C:\\dev\\hirn\\nope_xyz.png' },
                _meta: { hirn: { toolCall: { toolName: 'read_image', extensionName: 'developer' } } }
              });
              emitUpdate({
                sessionUpdate: 'tool_call_update',
                toolCallId: 'tc-img',
                status: 'failed',
                content: [{ type: 'content', content: { type: 'text', text: 'Error: failed to read image file' } }]
              });
              emitUpdate({
                sessionUpdate: 'tool_call_update',
                toolCallId: 'tc-img',
                title: 'reading image file',
                _meta: { hirn: { toolCall: { toolName: 'read_image', extensionName: 'developer' } } }
              });
              reply(msg.id, { stopReason: 'end_turn' });
            }, 10);
          }
        }
      })
    );

    const sess = store.createSession('hirn-local', 'Trailing Update Test', false, false);
    await store.sendMessage(sess.id, 'read missing image');

    const tc = JSON.parse(JSON.stringify(store.activeSession.messages[1].toolCalls))[0];
    expect(tc).toMatchObject({
      id: 'tc-img',
      name: 'read image · C:\\dev\\hirn\\nope_xyz.png',
      status: 'failed',
      error: 'Error: failed to read image file'
    });
  });

  test('interleaved thought, text, tool_call, and text populate msg.parts chronologically', async () => {
    const store = await createIsolatedStore(async () =>
      createMockStream({
        handlers: {
          [acp.methods.agent.session.prompt](msg, { emitUpdate, emitText, reply }) {
            setTimeout(() => {
              emitUpdate({ sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'Think ' } });
              emitUpdate({ sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'first.' } });
              emitText('Checking ');
              emitText('files:');
              emitUpdate({ sessionUpdate: 'tool_call', toolCallId: 'tc-1', title: 'shell · ls', rawInput: { command: 'ls' } });
              emitUpdate({ sessionUpdate: 'tool_call_update', toolCallId: 'tc-1', status: 'completed', rawOutput: { stdout: 'README.md', stderr: '', exit_code: 0 } });
              emitText('All ');
              emitText('done.');
              reply(msg.id, { stopReason: 'end_turn' });
            }, 10);
          }
        }
      })
    );

    const sess = store.createSession('hirn-local', 'Parts Order Test', false, false);
    await store.sendMessage(sess.id, 'check');

    const assistant = JSON.parse(JSON.stringify(store.activeSession.messages[1]));
    expect(assistant.parts).toEqual([
      { type: 'thought', text: 'Think first.' },
      { type: 'text', text: 'Checking files:' },
      { type: 'tool_call', toolCallId: 'tc-1' },
      { type: 'text', text: 'All done.' }
    ]);
    expect(assistant.thoughts).toBe('Think first.');
    expect(assistant.content).toBe('Checking files:All done.');
    expect(assistant.toolCalls[0].status).toBe('completed');
  });

  test('renderMarkdown formats headings, emphasis, code, lists, and GFM tables', () => {
    const md = [
      '## Summary', '', 'Updated **SessionStore** with `nextId` helper.', '',
      '1. First item', '2. Second item', '', '- Bullet A', '- Bullet B', '',
      '```ts', 'const x = 1;', '```', '',
      '| Task | Status |', '|------|--------|', '| Tests | Done |', '',
      '<script>alert(1)</script>'
    ].join('\n');

    const html = renderMarkdown(md);
    for (const tag of ['<h2>Summary</h2>', '<strong>SessionStore</strong>', '<code>nextId</code>', '<ol>', '<ul>', '<pre><code', '<table>', '<thead>', '<tbody>']) {
      expect(html).toContain(tag);
    }
    expect(html).not.toContain('<script>');
  });

  test('loadSessionsFromDisk normalizes legacy sessions missing availableModels and supports switching', async () => {
    const prevLocalStorage = globalThis.localStorage;
    const saved = [
      { id: 'old-1', title: 'First Old Chat', agentId: 'hirn-local', agentName: 'Hirn Agent (Local)', selectedModelId: 'model-a', status: 'working', messages: [{ id: 'm1', role: 'user', content: 'hi old 1', timestamp: 100 }], createdAt: 100, updatedAt: 100, isDraft: false },
      { id: 'old-2', title: 'Second Old Chat', agentId: 'hirn-local', agentName: 'Hirn Agent (Local)', selectedModelId: 'model-b', status: 'error', messages: [{ id: 'm2', role: 'user', content: 'hi old 2', timestamp: 200 }], createdAt: 200, updatedAt: 200, isDraft: false }
    ];
    globalThis.localStorage = { getItem: (k) => (k === 'hirn_saved_sessions' ? JSON.stringify(saved) : null), setItem: () => {} };

    try {
      const store = new SessionStore();
      await store.loadSessionsFromDisk();

      expect(store.sessions).toHaveLength(2);
      expect(store.sessions[0].availableModels).toEqual([]);
      expect(store.sessions[1].availableModels).toEqual([]);
      expect(store.sessions[0].status).toBe('idle');
      expect(store.sessions[1].status).toBe('idle');

      store.selectSession('old-2');
      expect(store.activeSession?.id).toBe('old-2');
      expect(store.activeSession?.availableModels).toEqual([]);

      store.selectSession('old-1');
      expect(store.activeSession?.id).toBe('old-1');
      expect(store.activeSession?.messages[0].content).toBe('hi old 1');
    } finally {
      globalThis.localStorage = prevLocalStorage;
    }
  });

  test('stopSession sends session/cancel, finalizes running tools, ignores late chunks, and allows follow-up', async () => {
    const cancelCalls = [];
    let promptCount = 0;
    let resolveCancelledPrompt = null;

    const store = await createIsolatedStore(async () =>
      createMockStream({
        sessionId: 'cancel-sess-1',
        handlers: {
          [acp.methods.agent.session.cancel](msg, { emitText }) {
            cancelCalls.push(msg.params);
            setTimeout(() => { emitText(' LATE_GHOST'); resolveCancelledPrompt?.(); }, 15);
          },
          [acp.methods.agent.session.prompt](msg, { emitUpdate, emitText, reply, fail }) {
            if (++promptCount === 1) {
              emitUpdate({ sessionUpdate: 'tool_call', toolCallId: 'tc-long', title: 'shell · sleep 60', rawInput: { command: 'sleep 60' } });
              emitText('Partial');
              resolveCancelledPrompt = () => { fail(msg.id, { code: -32800, message: 'Request cancelled' }); resolveCancelledPrompt = null; };
            } else {
              setTimeout(() => { emitText('Recovered reply'); reply(msg.id, { stopReason: 'end_turn' }); }, 10);
            }
          }
        }
      })
    );

    const sess = store.createSession('hirn-local', 'Cancel Test', false, false);
    const firstTurn = store.sendMessage(sess.id, 'do something long');

    await sleep(40);
    expect(sess.status).toBe('working');
    expect(sess.messages[1].toolCalls[0].status).toBe('running');

    await store.stopSession(sess.id);
    await firstTurn;
    await sleep(40);

    expect(cancelCalls).toEqual([{ sessionId: 'cancel-sess-1' }]);
    expect(sess.status).toBe('idle');
    expect(sess.messages[1].toolCalls[0].status).toBe('completed');
    expect(sess.messages[1].content).toBe('Partial');
    expect(sess.messages.some((m) => m.isError)).toBe(false);

    await store.sendMessage(sess.id, 'follow up');
    expect(sess.messages).toHaveLength(4);
    expect(sess.messages[3].content).toBe('Recovered reply');
  });

  test('session/load resumes existing acpSessionId and suppresses replayed history updates', async () => {
    const loadCalls = [];
    const store = await createIsolatedStore(async () =>
      createMockStream({
        agentCapabilities: { loadSession: true },
        handlers: {
          [acp.methods.agent.session.load](msg, { emitText, reply }) {
            loadCalls.push(msg.params);
            emitText('REPLAYED_HISTORY', msg.params.sessionId);
            setTimeout(() => reply(msg.id, { modes: { currentModeId: 'auto', availableModes: [{ id: 'auto', name: 'auto' }] }, configOptions: [] }), 10);
          },
          [acp.methods.agent.session.prompt](msg, { emitText, reply }) {
            setTimeout(() => { emitText('Fresh continuation', msg.params.sessionId); reply(msg.id, { stopReason: 'end_turn' }); }, 10);
          }
        }
      })
    );

    store.sessions.push({
      id: 'resumed-1', title: 'Resumed Chat', agentId: 'hirn-local', agentName: 'Hirn Agent (Local)',
      selectedModelId: '', availableModels: [], status: 'idle', acpSessionId: 'prev-acp-1',
      messages: [
        { id: 'old-u', role: 'user', content: 'old question', timestamp: 1 },
        { id: 'old-a', role: 'assistant', content: 'old answer', timestamp: 2 }
      ],
      createdAt: 1, updatedAt: 2, isDraft: false
    });

    await store.sendMessage('resumed-1', 'continue please');
    const sess = store.sessions.find((s) => s.id === 'resumed-1');

    expect(loadCalls).toHaveLength(1);
    expect(loadCalls[0].sessionId).toBe('prev-acp-1');
    expect(sess.messages).toHaveLength(4);
    expect(sess.messages[1].content).toBe('old answer');
    expect(sess.messages[3].content).toBe('Fresh continuation');
    expect(sess.messages.some((m) => m.content.includes('REPLAYED_HISTORY'))).toBe(false);
  });

  test('setMode calls session/set_mode, syncs current_mode_update, and works before connecting', async () => {
    const setModeCalls = [];
    let stream;
    const store = await createIsolatedStore(async () => {
      stream = createMockStream({
        sessionId: 'mode-sess-1',
        handlers: {
          [acp.methods.agent.session.new](msg, { reply }) {
            reply(msg.id, {
              sessionId: 'mode-sess-1',
              modes: {
                currentModeId: 'auto',
                availableModes: [
                  { id: 'auto', name: 'auto', description: 'Auto' },
                  { id: 'approve', name: 'approve', description: 'Ask before every tool call' },
                  { id: 'chat', name: 'chat', description: 'Chat only' }
                ]
              },
              configOptions: [{
                id: 'mode', name: 'Mode', category: 'mode', type: 'select', currentValue: 'auto',
                options: [{ value: 'auto', name: 'auto' }, { value: 'approve', name: 'approve' }, { value: 'chat', name: 'chat' }]
              }]
            });
          },
          [acp.methods.agent.session.setMode](msg, { reply }) {
            setModeCalls.push(msg.params);
            reply(msg.id, {});
          }
        }
      });
      return stream;
    });

    store.sessions.push({
      id: 'mode-test-1', title: 'Mode Test', agentId: 'hirn-local', agentName: 'Hirn Agent (Local)',
      selectedModelId: '', availableModels: [], status: 'idle',
      modeConfig: { configId: 'mode', currentModeId: 'auto', modes: [{ id: 'auto', name: 'auto' }, { id: 'approve', name: 'approve' }, { id: 'chat', name: 'chat' }] },
      messages: [], createdAt: 1, updatedAt: 1, isDraft: false
    });

    await store.setMode('mode-test-1', 'chat');
    const sess = store.sessions.find((s) => s.id === 'mode-test-1');
    expect(sess.modeConfig.currentModeId).toBe('chat');
    expect(setModeCalls[0]).toEqual({ sessionId: 'mode-sess-1', modeId: 'chat' });

    stream.emitUpdate({ sessionUpdate: 'current_mode_update', currentModeId: 'approve' });
    await sleep(20);
    expect(sess.modeConfig.currentModeId).toBe('approve');
  });

  test('interactive permission request pauses in waiting_for_input and sends chosen decision', async () => {
    const permissionResponses = [];
    let promptId;
    const store = await createIsolatedStore(async () =>
      createMockStream({
        sessionId: 'perm-sess-1',
        onMessage(msg, { emitText, reply }) {
          if (msg.id === 99 && msg.result) {
            permissionResponses.push(msg.result);
            emitText('Tool rejected by user.');
            reply(promptId, { stopReason: 'end_turn' });
            return true;
          }
        },
        handlers: {
          [acp.methods.agent.session.prompt](msg, { controller }) {
            promptId = msg.id;
            setTimeout(() => controller.enqueue({
              jsonrpc: '2.0', id: 99, method: acp.methods.client.session.requestPermission,
              params: {
                sessionId: 'perm-sess-1',
                toolCall: { toolCallId: 'tc-perm-1', title: 'shell', rawInput: { command: 'echo hi' } },
                options: ['allow_always', 'allow_once', 'reject_once', 'reject_always'].map((k) => ({ optionId: k, name: k, kind: k }))
              }
            }), 10);
          }
        }
      })
    );

    const sess = store.createSession('hirn-local', 'Perm Test', false, false);
    const turnPromise = store.sendMessage(sess.id, 'run echo');

    await sleep(40);
    expect(sess.status).toBe('waiting_for_input');
    expect(sess.pendingPermissions).toHaveLength(1);
    const req = sess.pendingPermissions[0];
    expect(req.toolName).toBe('shell');
    expect(req.toolArguments).toEqual({ command: 'echo hi' });

    store.resolvePermission(sess.id, req.requestId, 'reject_once');
    await turnPromise;

    expect(permissionResponses).toEqual([{ outcome: { outcome: 'selected', optionId: 'reject_once' } }]);
    expect(sess.pendingPermissions).toHaveLength(0);
    expect(sess.status).toBe('idle');
    expect(sess.messages[1].content).toBe('Tool rejected by user.');
  });

  test('stopSession cancels pending permission request with cancelled outcome', async () => {
    const permissionResponses = [];
    let promptId;
    const store = await createIsolatedStore(async () =>
      createMockStream({
        sessionId: 'perm-cancel-1',
        onMessage(msg) {
          if (msg.id === 101 && msg.result) { permissionResponses.push(msg.result); return true; }
        },
        handlers: {
          [acp.methods.agent.session.prompt](msg, { controller }) {
            promptId = msg.id;
            setTimeout(() => controller.enqueue({
              jsonrpc: '2.0', id: 101, method: acp.methods.client.session.requestPermission,
              params: {
                sessionId: 'perm-cancel-1',
                toolCall: { toolCallId: 'tc-perm-2', title: 'shell', rawInput: { command: 'rm -rf foo' } },
                options: [{ optionId: 'allow_once', name: 'allow_once', kind: 'allow_once' }]
              }
            }), 10);
          },
          [acp.methods.agent.session.cancel](_msg, { reply }) {
            reply(promptId, { stopReason: 'cancelled' });
          }
        }
      })
    );

    const sess = store.createSession('hirn-local', 'Perm Cancel Test', false, false);
    const turnPromise = store.sendMessage(sess.id, 'dangerous cmd');

    await sleep(40);
    expect(sess.status).toBe('waiting_for_input');
    expect(sess.pendingPermissions).toHaveLength(1);

    await store.stopSession(sess.id);
    await turnPromise;
    await sleep(20);

    expect(permissionResponses).toEqual([{ outcome: { outcome: 'cancelled' } }]);
    expect(sess.pendingPermissions).toHaveLength(0);
    expect(sess.status).toBe('idle');
  });

  test('resolveAttachmentPath relativizes inside-project paths and preserves full paths outside project', () => {
    expect(resolveAttachmentPath('C:\\dev\\hirn\\DESIGN.md', 'C:\\dev\\hirn', false)).toMatchObject({
      label: 'DESIGN.md', targetPath: 'DESIGN.md', isInsideProject: true, token: '[Attached File: DESIGN.md](DESIGN.md)'
    });
    expect(resolveAttachmentPath('C:\\dev\\hirn\\desktop\\src\\App.svelte', 'C:\\dev\\hirn', false)).toMatchObject({
      label: 'App.svelte', targetPath: 'desktop/src/App.svelte', isInsideProject: true, token: '[Attached File: App.svelte](desktop/src/App.svelte)'
    });
    expect(resolveAttachmentPath('C:\\Users\\Marten\\Downloads\\spec.pdf', 'C:\\dev\\hirn', false)).toMatchObject({
      label: 'spec.pdf', targetPath: 'C:\\Users\\Marten\\Downloads\\spec.pdf', isInsideProject: false, token: '[Attached File: spec.pdf](C:\\Users\\Marten\\Downloads\\spec.pdf)'
    });
    expect(resolveAttachmentPath('C:\\dev\\hirn2\\file.md', 'C:\\dev\\hirn', false)).toMatchObject({
      label: 'file.md', targetPath: 'C:\\dev\\hirn2\\file.md', isInsideProject: false, token: '[Attached File: file.md](C:\\dev\\hirn2\\file.md)'
    });

    const withParens = resolveAttachmentPath('C:\\Users\\Marten\\My Spec (v2).md', 'C:\\dev\\hirn', false);
    expect(withParens).toMatchObject({ isInsideProject: false, label: 'My Spec (v2).md', token: '[Attached File: My Spec (v2).md](<C:\\Users\\Marten\\My Spec (v2).md>)' });
    expect(parseUserMessageSegments(`Read ${withParens.token}`)).toEqual([
      { type: 'text', text: 'Read ' },
      { type: 'file', label: 'My Spec (v2).md', path: 'C:\\Users\\Marten\\My Spec (v2).md' }
    ]);
  });

  test('parseUserMessageSegments extracts inline files, folders, commands, and mentions without matching emails/URLs', () => {
    const content = 'Use /code_review on [Attached Folder: desktop/src](desktop/src) and @docs/domain.md; email a@b.com or visit https://example.com/a/b\n\n[Attached File: DESIGN.md](DESIGN.md)';
    expect(parseUserMessageSegments(content)).toEqual([
      { type: 'text', text: 'Use ' },
      { type: 'command', text: '/code_review' },
      { type: 'text', text: ' on ' },
      { type: 'folder', label: 'src', path: 'desktop/src' },
      { type: 'text', text: ' and ' },
      { type: 'mention', text: '@docs/domain.md' },
      { type: 'text', text: '; email a@b.com or visit https://example.com/a/b\n\n' },
      { type: 'file', label: 'DESIGN.md', path: 'DESIGN.md' }
    ]);
  });

  test('discovers built-in, platform, MCP, and orphan tools; toggles session-only; updates permissions', async () => {
    const ext = {
      developer: { type: 'builtin', name: 'developer', display_name: 'Developer', description: 'Files and shell' },
      apps: { type: 'platform', name: 'apps', display_name: 'Apps', description: 'Custom apps' },
      computercontroller: { type: 'builtin', name: 'computercontroller', display_name: 'Computer Controller', description: 'Desktop control' },
      linear: { type: 'mcp', server: { name: 'linear', command: 'linear-mcp', args: [], env: [] }, description: 'Linear MCP' }
    };
    const configEntries = [
      { configKey: 'developer', enabled: true, extension: ext.developer },
      { configKey: 'apps', enabled: true, extension: ext.apps },
      { configKey: 'computercontroller', enabled: false, extension: ext.computercontroller },
      { configKey: 'linear', enabled: true, extension: ext.linear }
    ];
    const toolsByExt = {
      developer: [{ name: 'edit', permission: null }, { name: 'shell', permission: 'never_allow' }],
      apps: [{ name: 'apps__list_apps', permission: 'always_allow' }],
      linear: [{ name: 'linear__list_issues', permission: null }]
    };
    const orphanTools = [{ name: 'platform__manage_schedule', description: 'Manage schedules', permission: null }];
    const active = new Set(['developer', 'apps', 'linear']);
    const overrides = new Map();
    const rpcCalls = [];
    const applyPerm = (t) => ({ ...t, permission: overrides.has(t.name) ? overrides.get(t.name) : t.permission });

    const stream = createMockStream({
      sessionId: 'tools-sess-1',
      onMessage(msg) { rpcCalls.push({ method: msg.method, params: msg.params }); },
      handlers: {
        '_goose/unstable/config/extensions/list': (msg, { reply }) => reply(msg.id, { extensions: configEntries }),
        '_goose/unstable/session/extensions/list': (msg, { reply }) => reply(msg.id, { extensions: [...active].map((n) => ext[n]) }),
        '_goose/unstable/session/extensions/remove': (msg, { reply }) => { active.delete(msg.params?.name); reply(msg.id, {}); },
        '_goose/unstable/session/extensions/add': (msg, { reply }) => { active.add(msg.params?.extension?.name || msg.params?.extension?.server?.name); reply(msg.id, {}); },
        '_goose/unstable/tools/list': (msg, { reply }) => {
          const name = msg.params?.extensionName;
          const tools = name ? (active.has(name) ? toolsByExt[name] ?? [] : []) : [...[...active].flatMap((n) => toolsByExt[n] ?? []), ...orphanTools];
          reply(msg.id, { tools: tools.map(applyPerm) });
        },
        '_goose/unstable/tools/permissions/set': (msg, { reply }) => {
          for (const item of msg.params?.toolPermissions ?? []) overrides.set(item.toolName, item.permission);
          reply(msg.id, {});
        }
      }
    });

    const store = await createIsolatedStore(async () => stream);
    const sess = store.createSession('hirn-local', 'Tools Test', false, false);
    await store.refreshSessionTools(sess.id, true);

    expect(sess.toolsState).toMatchObject({ discovered: true, supportsDynamicExtensions: true });
    const byId = () => new Map(JSON.parse(JSON.stringify(sess.toolsState.extensions)).map((e) => [e.id, e]));
    expect(byId().get('ext:developer')).toMatchObject({ category: 'builtin', activeInSession: true });
    expect(byId().get('ext:apps')).toMatchObject({ category: 'platform', activeInSession: true });
    expect(byId().get('ext:linear')).toMatchObject({ category: 'mcp', activeInSession: true });
    expect(byId().get('ext:computercontroller')).toMatchObject({ category: 'builtin', activeInSession: false });
    expect(byId().get('ext:developer').tools).toMatchObject([{ displayName: 'edit', permission: 'default' }, { displayName: 'shell', permission: 'off' }]);
    expect(byId().get('ext:apps').tools[0]).toMatchObject({ displayName: 'list_apps', permission: 'allow' });
    expect(byId().get('ext:linear').tools[0]).toMatchObject({ displayName: 'list_issues', permission: 'default' });
    expect(byId().get('ext:_core').displayName).toBe('Core Platform');
    expect(byId().get('ext:_core').rawConfig).toBeUndefined();
    expect(byId().get('ext:_core').tools.map((t) => t.name)).toContain('platform__manage_schedule');

    // Session-only toggle off/on (must never call config/extensions/set-enabled)
    await store.toggleSessionExtension(sess.id, 'ext:developer', false);
    expect(rpcCalls.find((c) => c.method === '_goose/unstable/session/extensions/remove')?.params).toEqual({ sessionId: 'tools-sess-1', name: 'developer' });
    expect(rpcCalls.some((c) => c.method === '_goose/unstable/config/extensions/set-enabled')).toBe(false);
    expect(byId().get('ext:developer')).toMatchObject({ activeInSession: false, tools: [] });

    await store.toggleSessionExtension(sess.id, 'ext:computercontroller', true);
    expect(rpcCalls.find((c) => c.method === '_goose/unstable/session/extensions/add')?.params).toEqual({ sessionId: 'tools-sess-1', extension: ext.computercontroller });
    expect(byId().get('ext:computercontroller').activeInSession).toBe(true);

    // Permissions update
    await store.toggleSessionExtension(sess.id, 'ext:developer', true);
    await store.setToolPermissions(sess.id, ['shell', 'edit'], 'ask');
    expect(rpcCalls.find((c) => c.method === '_goose/unstable/tools/permissions/set')?.params).toEqual({
      toolPermissions: [{ toolName: 'shell', permission: 'ask_before' }, { toolName: 'edit', permission: 'ask_before' }]
    });
    expect(byId().get('ext:developer').tools.map((t) => t.permission)).toEqual(['ask', 'ask']);
  });

  test('non-Goose ACP agent (-32601) falls back cleanly without error cards', async () => {
    const store = await createIsolatedStore(async () =>
      createMockStream({
        sessionId: 'generic-sess-1',
        sessionMeta: { extensionResults: [{ name: 'developer', success: true }] }
      })
    );
    const sess = store.createSession('hirn-local', 'Fallback Test', false, false);
    await store.refreshSessionTools(sess.id, true);

    expect(sess.toolsState).toMatchObject({ discovered: true, supportsDynamicExtensions: false });
    const devFallback = sess.toolsState.extensions.find((e) => e.name === 'developer');
    expect(devFallback?.activeInSession).toBe(true);
    expect(devFallback?.rawConfig).toBeUndefined();
    expect(sess.messages.some((m) => m.isError)).toBe(false);
  });
});
