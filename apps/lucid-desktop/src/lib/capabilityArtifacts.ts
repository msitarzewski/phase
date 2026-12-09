// Presentation-side checks for capability mesh artifacts. The native layer
// already verified each artifact's SHA-256, type and magic bytes; these
// checks run again before anything reaches an <img>, <audio>, <video>,
// canvas or sandboxed frame, and keep `.glb` and SVG previews network-less.
// DOM-free so they run under `node --test`.

export type ArtifactKind = "image" | "svg" | "audio" | "video" | "model" | "text";

const KIND_BY_MIME: Record<string, ArtifactKind> = {
  "image/png": "image",
  "image/jpeg": "image",
  "image/webp": "image",
  "image/svg+xml": "svg",
  "audio/wav": "audio",
  "audio/x-wav": "audio",
  "audio/mpeg": "audio",
  "audio/ogg": "audio",
  "audio/flac": "audio",
  "video/mp4": "video",
  "video/webm": "video",
  "model/gltf-binary": "model",
  "text/plain": "text",
  "text/markdown": "text",
  "application/json": "text",
  "text/csv": "text",
};

/** Renderable kind for an allowlisted MIME; `null` for anything else. */
export function artifactKind(mime: unknown): ArtifactKind | null {
  return typeof mime === "string" && Object.hasOwn(KIND_BY_MIME, mime) ? KIND_BY_MIME[mime]! : null;
}

export function isTextMime(mime: string): boolean {
  return artifactKind(mime) === "text";
}

const BASE64 = /^[A-Za-z0-9+/]+={0,2}$/;

export function isBase64(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 && value.length % 4 === 0 && BASE64.test(value);
}

export function decodeBase64(value: string): Uint8Array {
  if (!isBase64(value)) throw new Error("Invalid artifact data");
  const native = (Uint8Array as unknown as { fromBase64?: (s: string) => Uint8Array }).fromBase64;
  if (typeof native === "function") return native(value);
  const binary = atob(value);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

export function encodeBase64(bytes: Uint8Array): string {
  const native = (bytes as unknown as { toBase64?: () => string }).toBase64;
  if (typeof native === "function") return native.call(bytes);
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(binary);
}

function startsWith(bytes: Uint8Array, prefix: readonly number[], at = 0): boolean {
  if (bytes.length < at + prefix.length) return false;
  return prefix.every((value, i) => bytes[at + i] === value);
}

const ascii = (text: string) => Array.from(text, (ch) => ch.charCodeAt(0));

/**
 * Magic bytes for every binary type an artifact card renders, and for PDF,
 * which is a capability input only (never rendered: `artifactKind` is null).
 */
export function bytesMatchMime(mime: string, bytes: Uint8Array): boolean {
  const riff = (form: string) => startsWith(bytes, ascii("RIFF")) && startsWith(bytes, ascii(form), 8);
  switch (mime) {
    case "image/png":
      return startsWith(bytes, [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    case "image/jpeg":
      return startsWith(bytes, [0xff, 0xd8, 0xff]);
    case "image/webp":
      return riff("WEBP");
    case "image/svg+xml":
      return isSvgDocument(new TextDecoder("utf-8", { fatal: false }).decode(bytes));
    case "audio/wav":
    case "audio/x-wav":
      return riff("WAVE");
    case "audio/mpeg":
      return startsWith(bytes, ascii("ID3")) || (bytes.length >= 2 && bytes[0] === 0xff && (bytes[1]! & 0xe0) === 0xe0);
    case "audio/ogg":
      return startsWith(bytes, ascii("OggS"));
    case "audio/flac":
      return startsWith(bytes, ascii("fLaC"));
    case "video/mp4":
      return startsWith(bytes, ascii("ftyp"), 4);
    case "video/webm":
      return startsWith(bytes, [0x1a, 0x45, 0xdf, 0xa3]);
    case "model/gltf-binary":
      return validateGlb(bytes).ok;
    case "application/pdf":
      // Same rule as the native layer (`capabilities.rs`): the header first.
      return startsWith(bytes, ascii("%PDF-"));
    default:
      return false;
  }
}

/**
 * Root element is `<svg`, after an optional byte-order mark, XML declaration,
 * comments and a doctype without an internal subset (no entity declarations).
 */
export function isSvgDocument(text: string): boolean {
  let rest = text.replace(/^﻿/, "").trimStart();
  for (;;) {
    if (rest.startsWith("<?xml")) {
      const end = rest.indexOf("?>");
      if (end < 0) return false;
      rest = rest.slice(end + 2).trimStart();
    } else if (rest.startsWith("<!--")) {
      const end = rest.indexOf("-->", 4);
      if (end < 0) return false;
      rest = rest.slice(end + 3).trimStart();
    } else if (rest.startsWith("<!DOCTYPE")) {
      const end = rest.indexOf(">");
      if (end < 0 || rest.slice(0, end).includes("[")) return false;
      rest = rest.slice(end + 1).trimStart();
    } else {
      break;
    }
  }
  return /^<svg[\s>/]/.test(rest);
}

/** Frame policy for SVG artifacts: no scripts, no network, no navigation. */
export const SVG_ARTIFACT_CSP =
  "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; " +
  "font-src 'none'; connect-src 'none'; media-src 'none'; frame-src 'none'; " +
  "object-src 'none'; base-uri 'none'; form-action 'none'";

/**
 * Attributes for the SVG artifact <iframe>. An empty `sandbox` grants
 * nothing: no scripts, no same-origin, no forms, no popups, no top
 * navigation. `csp` is enforced by Chromium-based WebViews; the document's
 * own meta policy enforces the same rules everywhere.
 */
export const SVG_FRAME_ATTRIBUTES = Object.freeze({
  sandbox: "",
  csp: SVG_ARTIFACT_CSP,
  referrerpolicy: "no-referrer",
  loading: "lazy",
} as const);

/**
 * An air-gapped document that shows the SVG only as an image. SVG in image
 * mode never runs scripts or loads external resources, and the frame's own
 * policy forbids both again. The SVG is never parsed into the app's DOM.
 */
export function buildSvgArtifactDoc(svgBase64: string, dark = false): string {
  if (!isBase64(svgBase64)) throw new Error("Invalid SVG artifact data");
  const text = new TextDecoder("utf-8", { fatal: true }).decode(decodeBase64(svgBase64));
  if (!isSvgDocument(text)) throw new Error("Artifact is not an SVG document");
  const background = dark ? "#202124" : "#ffffff";
  return (
    `<!doctype html><html><head><meta charset="utf-8">` +
    `<meta http-equiv="Content-Security-Policy" content="${SVG_ARTIFACT_CSP}">` +
    `<meta name="referrer" content="no-referrer">` +
    `<style>html,body{margin:0;height:100%;background:${background};}` +
    `body{display:flex;align-items:center;justify-content:center;}` +
    `img{max-width:100%;max-height:100%;object-fit:contain;}</style></head>` +
    `<body><img alt="" src="data:image/svg+xml;base64,${svgBase64}"></body></html>`
  );
}

// ---------------------------------------------------------------------------
// glTF 2.0 binary (.glb)

const GLB_MAGIC = 0x46546c67; // "glTF"
const CHUNK_JSON = 0x4e4f534a; // "JSON"
const CHUNK_BIN = 0x004e4942; // "BIN\0"
const MAX_GLB_JSON_BYTES = 8 * 1024 * 1024;

export interface GlbHeader {
  ok: boolean;
  error?: string;
  version?: number;
  json?: Record<string, unknown>;
  /** The BIN chunk, when present. */
  bin?: Uint8Array;
}

/** Strict glTF 2.0 binary container check: magic, version, length, chunks. */
export function validateGlb(bytes: Uint8Array): GlbHeader {
  if (bytes.length < 20) return { ok: false, error: "Too short for a glTF binary" };
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint32(0, true) !== GLB_MAGIC) return { ok: false, error: "Missing glTF header" };
  const version = view.getUint32(4, true);
  if (version !== 2) return { ok: false, error: `Unsupported glTF version ${version}` };
  if (view.getUint32(8, true) !== bytes.length) return { ok: false, error: "Declared length does not match" };
  const jsonLength = view.getUint32(12, true);
  if (view.getUint32(16, true) !== CHUNK_JSON) return { ok: false, error: "First chunk is not JSON" };
  if (jsonLength === 0 || jsonLength > MAX_GLB_JSON_BYTES || 20 + jsonLength > bytes.length) {
    return { ok: false, error: "Invalid JSON chunk" };
  }
  let json: unknown;
  try {
    json = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(20, 20 + jsonLength)));
  } catch {
    return { ok: false, error: "Unreadable JSON chunk" };
  }
  if (!json || typeof json !== "object" || Array.isArray(json)) return { ok: false, error: "Invalid glTF JSON" };
  let bin: Uint8Array | undefined;
  const binAt = 20 + jsonLength;
  if (binAt + 8 <= bytes.length) {
    const binLength = view.getUint32(binAt, true);
    if (view.getUint32(binAt + 4, true) === CHUNK_BIN && binAt + 8 + binLength <= bytes.length) {
      bin = bytes.subarray(binAt + 8, binAt + 8 + binLength);
    }
  }
  return { ok: true, version, json: json as Record<string, unknown>, bin };
}

type Json = Record<string, unknown>;
const isJson = (value: unknown): value is Json => !!value && typeof value === "object" && !Array.isArray(value);
/** Objects only, for counting. Not for index lookups: it drops entries. */
const list = (value: unknown): Json[] => (Array.isArray(value) ? value.filter(isJson) : []);
/** Index-stable: an entry that is not an object becomes null, never shifts later indices. */
const table = (value: unknown): (Json | null)[] =>
  Array.isArray(value) ? value.map((item) => (isJson(item) ? item : null)) : [];
const int = (value: unknown): number | null =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;

export interface GlbSummary {
  generator: string | null;
  meshes: number;
  primitives: number;
  nodes: number;
  materials: number;
  textures: number;
  animations: number;
  vertices: number;
  triangles: number;
  /** Buffer or image URIs outside the file. They are never fetched. */
  externalUris: number;
  /** Extensions the file requires, e.g. Draco compression. */
  requiredExtensions: string[];
  /** Axis-aligned size from the POSITION accessor bounds, if declared. */
  size: [number, number, number] | null;
}

export function summarizeGlb(json: Json): GlbSummary {
  const meshes = list(json.meshes);
  const accessors = table(json.accessors);
  let primitives = 0;
  let vertices = 0;
  let triangles = 0;
  const min = [Infinity, Infinity, Infinity];
  const max = [-Infinity, -Infinity, -Infinity];
  for (const mesh of meshes) {
    for (const primitive of list(mesh.primitives)) {
      primitives += 1;
      const attributes = primitive.attributes as Json | undefined;
      const position = accessors[int(attributes?.POSITION) ?? -1];
      const count = int(position?.count) ?? 0;
      vertices += count;
      const mode = primitive.mode ?? 4;
      if (mode === 4) {
        const indices = accessors[int(primitive.indices) ?? -1];
        triangles += Math.floor((int(indices?.count) ?? count) / 3);
      }
      const lo = position?.min;
      const hi = position?.max;
      if (Array.isArray(lo) && Array.isArray(hi) && lo.length >= 3 && hi.length >= 3) {
        for (let axis = 0; axis < 3; axis += 1) {
          const a = Number(lo[axis]);
          const b = Number(hi[axis]);
          if (Number.isFinite(a) && Number.isFinite(b)) {
            min[axis] = Math.min(min[axis]!, a);
            max[axis] = Math.max(max[axis]!, b);
          }
        }
      }
    }
  }
  const external = [...list(json.buffers), ...list(json.images)].filter(
    (item) => typeof item.uri === "string" && !item.uri.startsWith("data:"),
  ).length;
  const asset = json.asset as Json | undefined;
  const generator = typeof asset?.generator === "string" ? asset.generator.slice(0, 80) : null;
  const size = min.every(Number.isFinite) && max.every(Number.isFinite)
    ? (max.map((v, i) => v - min[i]!) as [number, number, number])
    : null;
  return {
    generator,
    meshes: meshes.length,
    primitives,
    nodes: list(json.nodes).length,
    materials: list(json.materials).length,
    textures: list(json.textures).length,
    animations: list(json.animations).length,
    vertices,
    triangles,
    externalUris: external,
    requiredExtensions: (Array.isArray(json.extensionsRequired) ? json.extensionsRequired : [])
      .filter((value): value is string => typeof value === "string")
      .slice(0, 8),
    size,
  };
}

export interface GlbPreviewGeometry {
  /** World-space vertex positions, xyz triples. */
  positions: Float32Array;
  /** Pairs of indices into `positions` (by vertex). */
  edges: Uint32Array;
  center: [number, number, number];
  radius: number;
}

type Mat4 = number[];
const IDENTITY: Mat4 = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];

function multiply(a: Mat4, b: Mat4): Mat4 {
  const out = new Array<number>(16).fill(0);
  for (let col = 0; col < 4; col += 1) {
    for (let row = 0; row < 4; row += 1) {
      let sum = 0;
      for (let k = 0; k < 4; k += 1) sum += a[k * 4 + row]! * b[col * 4 + k]!;
      out[col * 4 + row] = sum;
    }
  }
  return out;
}

function numbers(value: unknown, length: number): number[] | null {
  return Array.isArray(value) && value.length === length && value.every((v) => typeof v === "number" && Number.isFinite(v))
    ? (value as number[])
    : null;
}

/** Column-major local matrix from `matrix` or translation/rotation/scale. */
function localMatrix(node: Json): Mat4 {
  const matrix = numbers(node.matrix, 16);
  if (matrix) return matrix;
  const [tx, ty, tz] = numbers(node.translation, 3) ?? [0, 0, 0];
  const [qx, qy, qz, qw] = numbers(node.rotation, 4) ?? [0, 0, 0, 1];
  const [sx, sy, sz] = numbers(node.scale, 3) ?? [1, 1, 1];
  return [
    (1 - 2 * (qy! * qy! + qz! * qz!)) * sx!, 2 * (qx! * qy! + qz! * qw!) * sx!, 2 * (qx! * qz! - qy! * qw!) * sx!, 0,
    2 * (qx! * qy! - qz! * qw!) * sy!, (1 - 2 * (qx! * qx! + qz! * qz!)) * sy!, 2 * (qy! * qz! + qx! * qw!) * sy!, 0,
    2 * (qx! * qz! + qy! * qw!) * sz!, 2 * (qy! * qz! - qx! * qw!) * sz!, (1 - 2 * (qx! * qx! + qy! * qy!)) * sz!, 0,
    tx!, ty!, tz!, 1,
  ];
}

const COMPONENT_BYTES: Record<number, number> = { 5121: 1, 5123: 2, 5125: 4, 5126: 4 };

/** The glTF tables an accessor lookup reads, each normalized once per preview. */
interface GlbTables {
  accessors: (Json | null)[];
  bufferViews: (Json | null)[];
  buffers: (Json | null)[];
}

/**
 * A bounded accessor view into the BIN chunk; null for anything unsupported.
 * Constant work per call: every table is already normalized.
 */
function accessorView(
  tables: GlbTables,
  bin: Uint8Array,
  data: DataView,
  index: unknown,
  type: string,
  componentTypes: readonly number[],
) {
  const accessor = tables.accessors[int(index) ?? -1];
  if (!accessor || accessor.type !== type || accessor.sparse !== undefined) return null;
  const componentType = int(accessor.componentType) ?? 0;
  if (!componentTypes.includes(componentType)) return null;
  const view = tables.bufferViews[int(accessor.bufferView) ?? -1];
  if (!view) return null;
  // Only the embedded BIN chunk (buffer 0 without a URI) is ever read.
  const buffer = tables.buffers[int(view.buffer) ?? -1];
  if (int(view.buffer) !== 0 || !buffer || buffer.uri !== undefined) return null;
  const components = type === "VEC3" ? 3 : 1;
  const size = COMPONENT_BYTES[componentType]!;
  const count = int(accessor.count) ?? 0;
  const stride = int(view.byteStride) || size * components;
  const offset = (int(view.byteOffset) ?? 0) + (int(accessor.byteOffset) ?? 0);
  const viewEnd = (int(view.byteOffset) ?? 0) + (int(view.byteLength) ?? 0);
  const last = offset + (count - 1) * stride + size * components;
  if (count === 0 || stride < size * components || last > viewEnd || viewEnd > bin.length) return null;
  const read = (i: number, c = 0) => {
    const at = offset + i * stride + c * size;
    switch (componentType) {
      case 5121: return data.getUint8(at);
      case 5123: return data.getUint16(at, true);
      case 5125: return data.getUint32(at, true);
      default: return data.getFloat32(at, true);
    }
  };
  return { count, read };
}

/**
 * Work limits for the canvas preview, independent of the vertex budget.
 * Exceeding any of them means no preview, never a stalled UI thread.
 */
export interface GlbPreviewLimits {
  /** Scene nodes. A node visit or a node reference costs one step; a tree of n nodes takes 2n. */
  nodes: number;
  /** Primitives examined across every drawn mesh instance, valid or not. */
  primitives: number;
  /** Accessor lookups (POSITION and indices), valid or not. */
  accessors: number;
}

export const GLB_PREVIEW_LIMITS: Readonly<GlbPreviewLimits> = Object.freeze({
  nodes: 4_096,
  primitives: 16_384,
  accessors: 32_768,
});

/**
 * Triangle-mesh wireframe for the zero-network canvas preview, with node
 * transforms applied. Bounded: at most `maxEdges` edges are kept (triangles
 * are sampled evenly beyond that), and the vertices and indices read across
 * every node and primitive share one budget, so a small file that reuses one
 * large accessor many times cannot exhaust memory. Node, primitive and
 * accessor work have their own budgets, charged before anything is checked,
 * so invalid or unsupported entries cost work too. Null when nothing can be
 * previewed, e.g. Draco-compressed, externally referenced or over-budget
 * geometry.
 */
export function glbPreviewGeometry(
  header: GlbHeader,
  maxEdges = 45_000,
  maxVertices = 2_000_000,
  limits: Partial<GlbPreviewLimits> = {},
): GlbPreviewGeometry | null {
  const json = header.json;
  const bin = header.bin;
  if (!header.ok || !json || !bin) return null;
  if (Array.isArray(json.extensionsRequired) && json.extensionsRequired.length > 0) return null;
  const budget = { ...GLB_PREVIEW_LIMITS, ...limits };
  if (Array.isArray(json.nodes) && json.nodes.length > budget.nodes) return null;
  // Every table is normalized once, index-stable, before any per-primitive work.
  const nodes = table(json.nodes);
  const meshes = table(json.meshes);
  const scenes = table(json.scenes);
  const tables: GlbTables = {
    accessors: table(json.accessors),
    bufferViews: table(json.bufferViews),
    buffers: table(json.buffers),
  };
  const data = new DataView(bin.buffer, bin.byteOffset, bin.byteLength);
  const childrenOf = (node: Json): unknown[] => (Array.isArray(node.children) ? node.children : []);

  const scene = scenes[int(json.scene) ?? 0];
  let roots: unknown[] = Array.isArray(scene?.nodes) ? scene.nodes : [];
  if (roots.length > budget.nodes) return null;
  if (roots.length === 0) {
    const isChild = new Uint8Array(nodes.length);
    for (const node of nodes) {
      if (!node) continue;
      const children = childrenOf(node);
      if (children.length > nodes.length) return null;
      for (const child of children) {
        const index = int(child);
        if (index !== null && index < nodes.length) isChild[index] = 1;
      }
    }
    roots = nodes.map((_, i) => i).filter((i) => !isChild[i]);
  }

  // Iterative depth-first walk: nothing recurses, so a deep chain cannot
  // overflow the stack. A node is queued at most once, so cycles and shared
  // nodes cost one step each.
  const draws: { mesh: Json; matrix: Mat4 }[] = [];
  const queued = new Uint8Array(nodes.length);
  const stack: { index: number; parent: Mat4 }[] = [];
  let nodeSteps = budget.nodes * 2;
  const enqueue = (references: unknown[], parent: Mat4): boolean => {
    for (let i = references.length - 1; i >= 0; i -= 1) {
      nodeSteps -= 1;
      if (nodeSteps < 0) return false;
      const index = int(references[i]);
      if (index === null || index >= nodes.length || queued[index] || !nodes[index]) continue;
      queued[index] = 1;
      stack.push({ index, parent });
    }
    return true;
  };
  if (!enqueue(roots, IDENTITY)) return null;
  for (let next = stack.pop(); next; next = stack.pop()) {
    nodeSteps -= 1;
    if (nodeSteps < 0) return null;
    const node = nodes[next.index]!;
    const matrix = multiply(next.parent, localMatrix(node));
    const mesh = meshes[int(node.mesh) ?? -1];
    if (mesh) draws.push({ mesh, matrix });
    if (!enqueue(childrenOf(node), matrix)) return null;
  }
  if (draws.length === 0) {
    const first = meshes.find((mesh): mesh is Json => mesh !== null);
    if (first) draws.push({ mesh: first, matrix: IDENTITY });
  }

  // Collect triangles first so sampling can be even across the whole model.
  const parts: { positions: Float32Array; triangles: Uint32Array }[] = [];
  let totalTriangles = 0;
  let vertexBudget = maxVertices;
  let indexBudget = maxVertices * 3;
  let primitiveSteps = budget.primitives;
  let accessorSteps = budget.accessors;
  for (const { mesh, matrix } of draws) {
    for (const primitive of Array.isArray(mesh.primitives) ? mesh.primitives : []) {
      // Charged before any check: invalid and unsupported primitives cost work too.
      primitiveSteps -= 1;
      if (primitiveSteps < 0) return null;
      if (!isJson(primitive) || (primitive.mode ?? 4) !== 4) continue;
      const attributes = isJson(primitive.attributes) ? primitive.attributes : undefined;
      accessorSteps -= 1;
      if (accessorSteps < 0) return null;
      const position = accessorView(tables, bin, data, attributes?.POSITION, "VEC3", [5126]);
      if (!position) continue;
      // Checked before anything is allocated for this primitive.
      vertexBudget -= position.count;
      if (vertexBudget < 0) return null;
      const positions = new Float32Array(position.count * 3);
      for (let i = 0; i < position.count; i += 1) {
        const x = position.read(i, 0);
        const y = position.read(i, 1);
        const z = position.read(i, 2);
        positions[i * 3] = matrix[0]! * x + matrix[4]! * y + matrix[8]! * z + matrix[12]!;
        positions[i * 3 + 1] = matrix[1]! * x + matrix[5]! * y + matrix[9]! * z + matrix[13]!;
        positions[i * 3 + 2] = matrix[2]! * x + matrix[6]! * y + matrix[10]! * z + matrix[14]!;
      }
      let triangles: Uint32Array;
      if (primitive.indices !== undefined) {
        accessorSteps -= 1;
        if (accessorSteps < 0) return null;
        const indices = accessorView(tables, bin, data, primitive.indices, "SCALAR", [5121, 5123, 5125]);
        if (!indices) continue;
        indexBudget -= indices.count;
        if (indexBudget < 0) return null;
        triangles = new Uint32Array(indices.count - (indices.count % 3));
        for (let i = 0; i < triangles.length; i += 1) {
          const value = indices.read(i);
          if (value >= position.count) return null;
          triangles[i] = value;
        }
      } else {
        triangles = new Uint32Array(position.count - (position.count % 3)).map((_, i) => i);
      }
      parts.push({ positions, triangles });
      totalTriangles += triangles.length / 3;
    }
  }
  if (totalTriangles === 0) return null;

  const step = Math.max(1, Math.ceil((totalTriangles * 3) / maxEdges));
  const vertexCount = parts.reduce((sum, part) => sum + part.positions.length / 3, 0);
  const positions = new Float32Array(vertexCount * 3);
  const edges: number[] = [];
  let base = 0;
  let triangleIndex = 0;
  for (const part of parts) {
    positions.set(part.positions, base * 3);
    for (let t = 0; t < part.triangles.length; t += 3, triangleIndex += 1) {
      if (triangleIndex % step !== 0) continue;
      const a = base + part.triangles[t]!;
      const b = base + part.triangles[t + 1]!;
      const c = base + part.triangles[t + 2]!;
      edges.push(a, b, b, c, c, a);
    }
    base += part.positions.length / 3;
  }

  const min = [Infinity, Infinity, Infinity];
  const max = [-Infinity, -Infinity, -Infinity];
  for (let i = 0; i < positions.length; i += 3) {
    for (let axis = 0; axis < 3; axis += 1) {
      const value = positions[i + axis]!;
      if (!Number.isFinite(value)) return null;
      min[axis] = Math.min(min[axis]!, value);
      max[axis] = Math.max(max[axis]!, value);
    }
  }
  const center = min.map((v, i) => (v + max[i]!) / 2) as [number, number, number];
  let radius = 0;
  for (let i = 0; i < positions.length; i += 3) {
    radius = Math.max(
      radius,
      Math.hypot(positions[i]! - center[0], positions[i + 1]! - center[1], positions[i + 2]! - center[2]),
    );
  }
  return { positions, edges: Uint32Array.from(edges), center, radius: radius || 1 };
}

// ---------------------------------------------------------------------------
// Formatting

export function formatLatency(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "—";
  return ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`;
}

export function formatModelSize(size: [number, number, number]): string {
  return size.map((value) => (value >= 100 ? value.toFixed(0) : value >= 10 ? value.toFixed(1) : value.toFixed(2))).join(" × ");
}
