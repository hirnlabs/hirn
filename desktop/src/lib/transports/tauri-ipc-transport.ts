import * as acp from '@agentclientprotocol/sdk';

export interface AcpStreamOptions {
  onError?: (err: any) => void;
}

export interface ExtendedAcpStream extends acp.Stream {
  pid?: number | null;
  disconnect?: () => Promise<void>;
}

export async function createTauriIpcStream(
  commandOrUrl: string,
  options?: AcpStreamOptions
): Promise<ExtendedAcpStream> {
  const parts = commandOrUrl.split(' ');
  const command = parts[0];
  const args = parts.slice(1);

  const { invoke } = await import('@tauri-apps/api/core');
  const { listen } = await import('@tauri-apps/api/event');

  let targetPid: number | null = null;
  let streamController: ReadableStreamDefaultController<acp.AnyMessage> | null = null;
  const pendingStdout: [number, string][] = [];
  const pendingStderr: [number, string][] = [];
  const pendingEnqueues: acp.AnyMessage[] = [];

  const handleStdout = (msgPid: number, line: string) => {
    if (msgPid !== targetPid || !line.trim()) return;
    try {
      const parsed = JSON.parse(line);
      if (streamController) {
        streamController.enqueue(parsed);
      } else {
        pendingEnqueues.push(parsed);
      }
    } catch {
      console.warn(`[TauriIpcStream PID ${targetPid}] Line parse warning:`, line);
    }
  };

  const handleStderr = (msgPid: number, line: string) => {
    if (msgPid !== targetPid || !line.trim()) return;
    console.warn(`[TauriIpcStream STDERR ${targetPid}]`, line);
    if (options?.onError) {
      options.onError({
        source: 'stdio',
        message: line.trim(),
        command: commandOrUrl,
        pid: targetPid
      });
    }
  };

  const stdoutUnlisten = await listen<[number, string]>('acp-stdout', (event) => {
    const [msgPid, line] = event.payload;
    if (targetPid === null) {
      pendingStdout.push([msgPid, line]);
      return;
    }
    handleStdout(msgPid, line);
  });

  const stderrUnlisten = await listen<[number, string]>('acp-stderr', (event) => {
    const [msgPid, line] = event.payload;
    if (targetPid === null) {
      pendingStderr.push([msgPid, line]);
      return;
    }
    handleStderr(msgPid, line);
  });

  let pid: number;
  try {
    pid = await invoke<number>('spawn_acp_agent', { command, args });
  } catch (err) {
    stdoutUnlisten();
    stderrUnlisten();
    throw err;
  }

  targetPid = pid;
  console.log(`[TauriIpcStream] Spawned ACP process PID ${pid} (${commandOrUrl})`);

  for (const [msgPid, line] of pendingStdout.splice(0)) {
    handleStdout(msgPid, line);
  }
  for (const [msgPid, line] of pendingStderr.splice(0)) {
    handleStderr(msgPid, line);
  }

  const readable = new ReadableStream<acp.AnyMessage>({
    start(controller) {
      streamController = controller;
      for (const message of pendingEnqueues.splice(0)) {
        controller.enqueue(message);
      }
    },
    cancel() {
      stdoutUnlisten();
      stderrUnlisten();
    }
  });

  const writable = new WritableStream<acp.AnyMessage>({
    async write(message) {
      const payload = JSON.stringify(message);
      try {
        await invoke('send_acp_stdin', { pid, message: payload });
      } catch (err) {
        if (options?.onError) {
          options.onError({
            source: 'ipc',
            message: `Failed to write stdin to PID ${pid}: ${err}`,
            command: commandOrUrl,
            pid
          });
        }
        throw err;
      }
    }
  });

  return {
    readable,
    writable,
    pid,
    async disconnect() {
      stdoutUnlisten();
      stderrUnlisten();
    }
  };
}
