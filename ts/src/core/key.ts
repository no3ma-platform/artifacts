import { sha256Bytes, utf8Encode } from "./sha256.ts";

/** Lowercase alphabet avoiding visually confusing characters when minting fresh IDs. */
const MINT_ALPHABET = "23456789abcdefghjkmnpqrstuvwxyz";

const KEY_SEG_RE = /^[A-Za-z0-9._-]+$/;
const SHAPE_IDENT_RE = /^[A-Za-z0-9_-]+$/;
const PREFIX_RE = /^[a-z][a-z0-9]{1,7}$/;
const SUFFIX_RE = /^[a-z0-9]{4}$/;
const UINT_RE = /^[0-9]+$/;

/** Versioned reference to an `ArtifactDefinition`: `<name>@<ver>` or `<ns>/<name>@<ver>`. */
export interface ShapeRef {
  namespace: string | null;
  name: string;
  version: number;
}

/** Validates and normalizes a storage-agnostic canonical key `<namespace>/<logical-path>`. */
export function parseCanonicalKey(raw: string): string {
  const s = raw.trim();
  if (!s || s.startsWith("/") || s.endsWith("/")) {
    throw new Error(`invalid canonical key '${s}': must be <namespace>/<path>`);
  }
  const parts = s.split("/");
  if (parts.length < 2) {
    throw new Error(`invalid canonical key '${s}': must include namespace and path`);
  }
  for (const seg of parts) {
    if (!seg || seg === "." || seg === "..") {
      throw new Error(`invalid segment '${seg}' in canonical key '${s}'`);
    }
    if (!KEY_SEG_RE.test(seg)) {
      throw new Error(`invalid character in segment '${seg}' of canonical key '${s}'`);
    }
  }
  return s;
}

export function keyNamespace(key: string): string {
  const idx = key.indexOf("/");
  return idx === -1 ? key : key.slice(0, idx);
}

export function keyLogicalPath(key: string): string {
  const idx = key.indexOf("/");
  return idx === -1 ? "" : key.slice(idx + 1);
}

export function isValidShapeIdent(s: string): boolean {
  return SHAPE_IDENT_RE.test(s);
}

export function isValidPrefix(prefix: string): boolean {
  return PREFIX_RE.test(prefix);
}

export function parseShapeRef(raw: string): ShapeRef {
  const s = raw.trim();
  const atIdx = s.lastIndexOf("@");
  if (atIdx === -1) {
    throw new Error(`invalid shape '${s}': expected <name>@<version>`);
  }
  const head = s.slice(0, atIdx);
  const verStr = s.slice(atIdx + 1);
  if (!UINT_RE.test(verStr)) {
    throw new Error(`invalid version '${verStr}' in shape '${s}'`);
  }
  const version = Number(verStr);
  if (!Number.isSafeInteger(version) || version <= 0 || version > 0xffffffff) {
    throw new Error(`invalid version ${version} in shape '${s}': versions start at 1`);
  }
  const slashIdx = head.indexOf("/");
  if (slashIdx !== -1) {
    const ns = head.slice(0, slashIdx);
    const nm = head.slice(slashIdx + 1);
    if (isValidShapeIdent(ns) && isValidShapeIdent(nm)) {
      return { namespace: ns, name: nm, version };
    }
    throw new Error(`invalid shape name '${head}' in '${s}'`);
  }
  if (!isValidShapeIdent(head)) {
    throw new Error(`invalid shape name '${head}' in '${s}'`);
  }
  return { namespace: null, name: head, version };
}

export function qualifiedShapeRef(namespace: string, name: string, version: number): ShapeRef {
  return { namespace, name, version };
}

export function formatShapeRef(shape: ShapeRef): string {
  return shape.namespace !== null
    ? `${shape.namespace}/${shape.name}@${shape.version}`
    : `${shape.name}@${shape.version}`;
}

export function shapeRefEquals(a: ShapeRef, b: ShapeRef): boolean {
  return a.namespace === b.namespace && a.name === b.name && a.version === b.version;
}

/** Validates and normalizes a typed collision-free short ID `<prefix>-<4chars>`. */
export function parseShortId(raw: string): string {
  const s = raw.trim();
  const dashIdx = s.indexOf("-");
  if (dashIdx === -1) {
    throw new Error(`invalid short id '${s}': expected <prefix>-<4chars>`);
  }
  const prefix = s.slice(0, dashIdx);
  const suffix = s.slice(dashIdx + 1);
  if (!isValidPrefix(prefix)) {
    throw new Error(`invalid short id prefix '${prefix}' in '${s}'`);
  }
  if (!SUFFIX_RE.test(suffix)) {
    throw new Error(
      `invalid short id suffix '${suffix}' in '${s}': expected 4 lowercase alphanumeric chars`,
    );
  }
  return s;
}

export function shortIdPrefix(id: string): string {
  const dashIdx = id.indexOf("-");
  return dashIdx === -1 ? "" : id.slice(0, dashIdx);
}

/**
 * Mints a collision-free short ID `<prefix>-<4chars>`.
 * When `seed` is provided, derives deterministically via SHA-256 byte-for-byte identical to Rust.
 */
export function mintShortId(
  prefix: string,
  existing: ReadonlySet<string>,
  seed?: string | null,
): string {
  if (!isValidPrefix(prefix)) {
    throw new Error(`invalid id_prefix '${prefix}'`);
  }
  const prefixBytes = utf8Encode(prefix);
  const seedBytes = seed !== undefined && seed !== null ? utf8Encode(seed) : null;
  const colon = new Uint8Array([0x3a]);

  for (let attempt = 0; attempt < 1024; attempt++) {
    const bytes = new Uint8Array(4);
    if (seedBytes !== null) {
      const attemptBytes = new Uint8Array(4);
      new DataView(attemptBytes.buffer).setUint32(0, attempt, true);
      const payload = new Uint8Array(prefixBytes.length + 1 + seedBytes.length + 1 + 4);
      let off = 0;
      payload.set(prefixBytes, off);
      off += prefixBytes.length;
      payload.set(colon, off);
      off += 1;
      payload.set(seedBytes, off);
      off += seedBytes.length;
      payload.set(colon, off);
      off += 1;
      payload.set(attemptBytes, off);
      const digest = sha256Bytes(payload);
      bytes.set(digest.subarray(0, 4));
    } else {
      globalThis.crypto.getRandomValues(bytes);
    }

    let suffix = "";
    for (let i = 0; i < 4; i++) {
      suffix += MINT_ALPHABET[bytes[i]! % MINT_ALPHABET.length]!;
    }
    const candidate = `${prefix}-${suffix}`;
    if (!existing.has(candidate)) {
      return parseShortId(candidate);
    }
  }
  throw new Error(`exhausted short-id space for prefix '${prefix}'`);
}
