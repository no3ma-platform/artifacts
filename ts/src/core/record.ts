/** A single normalized, storage-agnostic Artifact record. */
export interface ArtifactRecord {
  key: string;
  shape: string;
  id: string;
  fields: Record<string, unknown>;
  body?: string | null;
  rev?: string | null;
}

/** Parsed inline wiki-link `[[id]]` or `[[id|title]]`. */
export interface WikiLink {
  id: string;
  label: string | null;
}

export function recordTitle(record: ArtifactRecord): string | null {
  if (Object.prototype.hasOwnProperty.call(record.fields, "title")) {
    return typeof record.fields.title === "string" ? record.fields.title : null;
  }
  if (Object.prototype.hasOwnProperty.call(record.fields, "name")) {
    return typeof record.fields.name === "string" ? record.fields.name : null;
  }
  return null;
}

const WIKI_LINK_RE = /\[\[([a-z][a-z0-9]{1,7}-[a-z0-9]{4})(?:\|([^\]]+))?\]\]/g;

export function extractWikiLinks(text: string): WikiLink[] {
  const out: WikiLink[] = [];
  WIKI_LINK_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = WIKI_LINK_RE.exec(text)) !== null) {
    out.push({
      id: match[1]!,
      label: match[2] !== undefined ? match[2].trim() : null,
    });
  }
  return out;
}

/** Refreshes inline `[[id|Old]]` labels from `titles`, returning `{ text, count }`. */
export function refreshWikiLinkLabels(
  text: string,
  titles: ReadonlyMap<string, string> | Readonly<Record<string, string>>,
): { text: string; count: number } {
  const getTitle =
    titles instanceof Map
      ? (id: string) => titles.get(id)
      : (id: string) => (titles as Readonly<Record<string, string>>)[id];

  let count = 0;
  const updated = text.replace(WIKI_LINK_RE, (whole, id: string) => {
    const currentTitle = getTitle(id);
    if (currentTitle === undefined) return whole;
    const expected = `[[${id}|${currentTitle}]]`;
    if (whole !== expected) {
      count += 1;
    }
    return expected;
  });
  return { text: updated, count };
}

function openingFence(trimmed: string): [string, number] | null {
  const first = trimmed[0];
  if (first !== "`" && first !== "~") return null;
  let count = 0;
  while (count < trimmed.length && trimmed[count] === first) {
    count++;
  }
  return count >= 3 ? [first, count] : null;
}

/**
 * Parses a Markdown body into `{ preamble, sections }` split on `## <name>`.
 * Lines starting with `## ` inside fenced code blocks (``` or ~~~) are kept as section content.
 */
export function parseSections(body: string): {
  preamble: string;
  sections: Array<[string, string]>;
} {
  const preamble: string[] = [];
  const sections: Array<[string, string[]]> = [];
  let activeFence: [string, number] | null = null;

  const pushLine = (line: string) => {
    if (sections.length > 0) {
      sections[sections.length - 1]![1].push(line);
    } else {
      preamble.push(line);
    }
  };

  // Match Rust `str::lines()` semantics (strips trailing single \n or \r\n).
  const lines = body === "" ? [] : body.replace(/\r?\n$/, "").split(/\r?\n/);
  for (const line of lines) {
    const trimmed = line.trimStart();
    if (activeFence !== null) {
      const [fenceCh, fenceLen] = activeFence;
      let count = 0;
      while (count < trimmed.length && trimmed[count] === fenceCh) {
        count++;
      }
      if (count >= fenceLen && trimmed.slice(count).trim() === "") {
        activeFence = null;
      }
      pushLine(line);
      continue;
    }
    const fence = openingFence(trimmed);
    if (fence !== null) {
      activeFence = fence;
      pushLine(line);
      continue;
    }
    if (line.startsWith("## ")) {
      sections.push([line.slice(3).trim(), []]);
    } else {
      pushLine(line);
    }
  }

  return {
    preamble: preamble.join("\n").trim(),
    sections: sections.map(([name, ls]) => [name, ls.join("\n").trim()]),
  };
}

export function renderSections(
  preamble: string,
  sections: ReadonlyArray<readonly [string, string]>,
): string {
  const blocks: string[] = [];
  if (preamble.trim().length > 0) {
    blocks.push(preamble.trim());
  }
  for (const [name, content] of sections) {
    if (content.trim().length === 0) {
      blocks.push(`## ${name}`);
    } else {
      blocks.push(`## ${name}\n\n${content.trim()}`);
    }
  }
  return blocks.join("\n\n");
}

export function getSection(body: string, name: string): string | null {
  const target = name.toLowerCase();
  const { sections } = parseSections(body);
  for (const [heading, content] of sections) {
    if (heading.toLowerCase() === target) return content;
  }
  return null;
}

export function setSection(body: string | null | undefined, name: string, content: string): string {
  const { preamble, sections } = parseSections(body ?? "");
  const target = name.toLowerCase();
  const trimmed = content.trim();
  const idx = sections.findIndex(([h]) => h.toLowerCase() === target);
  if (idx !== -1) {
    sections[idx]![1] = trimmed;
  } else {
    sections.push([name, trimmed]);
  }
  return renderSections(preamble, sections);
}

export function appendSection(
  body: string | null | undefined,
  name: string,
  addition: string,
): string {
  const { preamble, sections } = parseSections(body ?? "");
  const target = name.toLowerCase();
  const add = addition.trim();
  const idx = sections.findIndex(([h]) => h.toLowerCase() === target);
  if (idx !== -1) {
    const existing = sections[idx]![1];
    if (existing.length === 0) {
      sections[idx]![1] = add;
    } else if (add.length > 0) {
      sections[idx]![1] = `${existing}\n${add}`;
    }
  } else {
    sections.push([name, add]);
  }
  return renderSections(preamble, sections);
}
