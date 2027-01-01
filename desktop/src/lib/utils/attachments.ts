export interface ResolvedAttachment {
  label: string;
  targetPath: string;
  fullPath: string;
  isFolder: boolean;
  isInsideProject: boolean;
  token: string;
}

export type UserMessageSegment =
  | { type: 'text'; text: string }
  | { type: 'file'; label: string; path: string }
  | { type: 'folder'; label: string; path: string }
  | { type: 'command'; text: string }
  | { type: 'mention'; text: string };

function isAbsolutePath(p: string): boolean {
  return /^[a-zA-Z]:[\\/]/.test(p) || p.startsWith('\\\\') || p.startsWith('/');
}

function normalizeForCompare(p: string): { normalized: string; comparable: string } {
  const slashes = p.replace(/\\/g, '/');
  const trimmed = slashes.length > 1 && !/^[a-zA-Z]:\/$/.test(slashes)
    ? slashes.replace(/\/+$/, '')
    : slashes;
  const isWinDrive = /^[a-zA-Z]:/.test(trimmed);
  const comparable = isWinDrive ? trimmed[0].toLowerCase() + trimmed.slice(1) : trimmed;
  return { normalized: trimmed, comparable };
}

export function getBaseName(p: string): string {
  const trimmed = p.replace(/[\\/]+$/, '');
  if (!trimmed) return p || '.';
  if (/^[a-zA-Z]:$/.test(trimmed)) return `${trimmed}\\`;
  const parts = trimmed.split(/[/\\]/);
  return parts[parts.length - 1] || trimmed;
}

function formatToken(label: string, targetPath: string, isFolder: boolean): string {
  const prefix = isFolder ? 'Attached Folder' : 'Attached File';
  const encodedTarget = /[()]/.test(targetPath) ? `<${targetPath}>` : targetPath;
  return `[${prefix}: ${label}](${encodedTarget})`;
}

export function resolveAttachmentPath(
  rawPath: string,
  projectRoot: string | undefined,
  isFolder: boolean
): ResolvedAttachment {
  const label = getBaseName(rawPath);

  if (!isAbsolutePath(rawPath)) {
    const clean = rawPath.replace(/\\/g, '/');
    return {
      label,
      targetPath: clean,
      fullPath: rawPath,
      isFolder,
      isInsideProject: true,
      token: formatToken(label, clean, isFolder)
    };
  }

  if (projectRoot && isAbsolutePath(projectRoot)) {
    const rawInfo = normalizeForCompare(rawPath);
    const rootInfo = normalizeForCompare(projectRoot);
    const rootPrefix = rootInfo.comparable.endsWith('/') ? rootInfo.comparable : `${rootInfo.comparable}/`;

    if (rawInfo.comparable === rootInfo.comparable) {
      const rootLabel = getBaseName(rawPath);
      return {
        label: rootLabel,
        targetPath: '.',
        fullPath: rawPath,
        isFolder,
        isInsideProject: true,
        token: formatToken(rootLabel, '.', isFolder)
      };
    }

    if (rawInfo.comparable.startsWith(rootPrefix)) {
      const rel = rawInfo.normalized.slice(rootPrefix.length).replace(/^\/+/, '') || '.';
      return {
        label,
        targetPath: rel,
        fullPath: rawPath,
        isFolder,
        isInsideProject: true,
        token: formatToken(label, rel, isFolder)
      };
    }
  }

  return {
    label,
    targetPath: rawPath,
    fullPath: rawPath,
    isFolder,
    isInsideProject: false,
    token: formatToken(label, rawPath, isFolder)
  };
}

const TOKEN_REGEX =
  /\[(Attached (?:File|Folder)): ([^\]]+)\]\((?:<([^>]+)>|([^)]+))\)|(^|\s)(\/[a-zA-Z][a-zA-Z0-9_-]*)|(^|\s)(@[a-zA-Z0-9_./:-]+)/g;

export function parseUserMessageSegments(content: string): UserMessageSegment[] {
  if (!content) return [];

  const segments: UserMessageSegment[] = [];
  const pushText = (text: string) => {
    if (!text) return;
    const last = segments[segments.length - 1];
    if (last && last.type === 'text') {
      last.text += text;
    } else {
      segments.push({ type: 'text', text });
    }
  };
  let lastIndex = 0;

  TOKEN_REGEX.lastIndex = 0;
  let match: RegExpExecArray | null;

  while ((match = TOKEN_REGEX.exec(content)) !== null) {
    const matchStart = match.index;
    if (matchStart > lastIndex) {
      pushText(content.slice(lastIndex, matchStart));
    }

    if (match[1]) {
      const isFolder = match[1] === 'Attached Folder';
      const rawLabel = match[2];
      const path = match[3] ?? match[4] ?? rawLabel;
      segments.push({ type: isFolder ? 'folder' : 'file', label: getBaseName(rawLabel), path });
    } else if (match[6]) {
      if (match[5]) {
        pushText(match[5]);
      }
      segments.push({ type: 'command', text: match[6] });
    } else if (match[8]) {
      if (match[7]) {
        pushText(match[7]);
      }
      segments.push({ type: 'mention', text: match[8] });
    }

    lastIndex = matchStart + match[0].length;
  }

  if (lastIndex < content.length) {
    pushText(content.slice(lastIndex));
  }

  return segments;
}
