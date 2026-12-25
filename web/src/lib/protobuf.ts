/**
 * Client-side schema-less Protocol Buffers wire-format decoder and hex dump
 * formatter for inspecting binary HTTP request/response bodies.
 */

export type ProtoDecodeResult =
  | { ok: true; data: Record<string, unknown> | Record<string, unknown>[] }
  | { ok: false; error: string };

const MAX_DEPTH = 8;
const MAX_FIELDS = 5000;
const MAX_HEX_BYTES = 64 * 1024;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);
const MIN_SAFE_BIGINT = BigInt(Number.MIN_SAFE_INTEGER);

/** Returns true if the Content-Type header indicates a Protobuf or gRPC payload. */
export function isProtobufContentType(contentType?: string): boolean {
  if (!contentType) return false;
  const ct = contentType.toLowerCase().split(";")[0].trim();
  return (
    ct === "application/x-protobuf" ||
    ct === "application/protobuf" ||
    ct === "application/vnd.google.protobuf" ||
    ct === "application/grpc" ||
    ct === "application/grpc-web" ||
    ct.startsWith("application/grpc+") ||
    ct.endsWith("+protobuf") ||
    ct.endsWith("+proto")
  );
}

/** Returns true if the payload looks like non-text binary data. */
export function isLikelyBinary(bytes: Uint8Array, contentType?: string): boolean {
  if (bytes.length === 0) return false;
  const ct = contentType?.toLowerCase().split(";")[0].trim() ?? "";
  if (ct === "application/octet-stream" || ct.startsWith("application/grpc")) {
    return true;
  }
  const sampleLen = Math.min(bytes.length, 512);
  let nonPrintable = 0;
  for (let i = 0; i < sampleLen; i++) {
    const b = bytes[i];
    if (b === 0) return true;
    if (b < 0x09 || (b > 0x0d && b < 0x20) || b === 0x7f) {
      nonPrintable++;
    }
  }
  return nonPrintable / sampleLen > 0.15;
}

/** Convert a BigInt to a safe JS number when lossless, otherwise decimal string. */
function bigIntToJson(value: bigint): number | string {
  if (value >= MIN_SAFE_BIGINT && value <= MAX_SAFE_BIGINT) {
    return Number(value);
  }
  return value.toString();
}

/** Encode a byte slice as standard base64 without stack overflow on large buffers. */
function bytesToBase64(bytes: Uint8Array): string {
  const chunkSize = 8192;
  let binary = "";
  for (let i = 0; i < bytes.length; i += chunkSize) {
    const chunk = bytes.subarray(i, Math.min(i + chunkSize, bytes.length));
    binary += String.fromCharCode.apply(null, Array.from(chunk));
  }
  return btoa(binary);
}

/** Strict UTF-8 + printable-text check to avoid misclassifying binary submessages as strings. */
function tryDecodePrintableUtf8(bytes: Uint8Array): string | null {
  if (bytes.length === 0) return "";
  try {
    const decoder = new TextDecoder("utf-8", { fatal: true });
    const text = decoder.decode(bytes);
    for (let i = 0; i < text.length; i++) {
      const code = text.charCodeAt(i);
      if (
        code === 0 ||
        (code < 0x20 && code !== 0x09 && code !== 0x0a && code !== 0x0d) ||
        code === 0x7f
      ) {
        return null;
      }
    }
    return text;
  } catch {
    return null;
  }
}

interface VarintResult {
  value: bigint;
  nextPos: number;
}

function readVarint(data: Uint8Array, start: number): VarintResult | null {
  let result = 0n;
  let shift = 0n;
  let pos = start;
  while (pos < data.length) {
    const byte = data[pos++];
    result |= BigInt(byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) {
      return { value: result, nextPos: pos };
    }
    shift += 7n;
    if (shift >= 70n) {
      return null;
    }
  }
  return null;
}

/** Insert a field into a decoded message object, preserving repeated fields as arrays. */
function appendField(
  obj: Record<string, unknown>,
  key: string,
  value: unknown,
): void {
  if (Object.prototype.hasOwnProperty.call(obj, key)) {
    const existing = obj[key];
    if (Array.isArray(existing)) {
      existing.push(value);
    } else {
      obj[key] = [existing, value];
    }
  } else {
    obj[key] = value;
  }
}

function decodeMessage(
  data: Uint8Array,
  depth: number,
  state: { fields: number },
): Record<string, unknown> | null {
  if (depth > MAX_DEPTH) return null;
  const obj: Record<string, unknown> = {};
  let pos = 0;

  while (pos < data.length) {
    if (++state.fields > MAX_FIELDS) return null;

    const tagRes = readVarint(data, pos);
    if (!tagRes) return null;
    pos = tagRes.nextPos;

    const fieldNumber = tagRes.value >> 3n;
    const wireType = Number(tagRes.value & 0x7n);
    if (fieldNumber <= 0n || fieldNumber > 536870911n) {
      return null;
    }

    const key = `field_${fieldNumber.toString()}`;

    switch (wireType) {
      case 0: {
        // Varint
        const valRes = readVarint(data, pos);
        if (!valRes) return null;
        pos = valRes.nextPos;
        appendField(obj, key, bigIntToJson(valRes.value));
        break;
      }
      case 1: {
        // 64-bit fixed
        if (pos + 8 > data.length) return null;
        const view = new DataView(data.buffer, data.byteOffset + pos, 8);
        const u64 = view.getBigUint64(0, true);
        pos += 8;
        appendField(obj, key, bigIntToJson(u64));
        break;
      }
      case 2: {
        // Length-delimited (string, bytes, or nested message)
        const lenRes = readVarint(data, pos);
        if (!lenRes) return null;
        if (lenRes.value > BigInt(data.length - lenRes.nextPos)) return null;
        const len = Number(lenRes.value);
        pos = lenRes.nextPos;
        const slice = data.subarray(pos, pos + len);
        pos += len;

        // Try nested message only if it contains non-empty bytes that aren't
        // clearly printable text; fall back cleanly to UTF-8 or base64.
        const printable = tryDecodePrintableUtf8(slice);
        if (printable !== null && slice.length > 0 && printable.length === slice.length && /^[\x20-\x7e\t\r\n]+$/.test(printable)) {
          appendField(obj, key, printable);
        } else if (slice.length > 0 && depth < MAX_DEPTH) {
          const snapshot = state.fields;
          const nested = decodeMessage(slice, depth + 1, state);
          if (nested && Object.keys(nested).length > 0) {
            appendField(obj, key, nested);
          } else {
            state.fields = snapshot;
            if (printable !== null) {
              appendField(obj, key, printable);
            } else {
              appendField(obj, key, `base64:${bytesToBase64(slice)}`);
            }
          }
        } else if (printable !== null) {
          appendField(obj, key, printable);
        } else {
          appendField(obj, key, `base64:${bytesToBase64(slice)}`);
        }
        break;
      }
      case 3:
      case 4: {
        // Deprecated start/end group wire types — stop parsing rather than guess
        return null;
      }
      case 5: {
        // 32-bit fixed
        if (pos + 4 > data.length) return null;
        const view = new DataView(data.buffer, data.byteOffset + pos, 4);
        const u32 = view.getUint32(0, true);
        pos += 4;
        appendField(obj, key, u32);
        break;
      }
      default:
        return null;
    }
  }

  return obj;
}

/**
 * Decode a raw protobuf payload (or gRPC 5-byte length-prefixed frame stream)
 * into a JSON-compatible structure keyed by `field_<number>`.
 */
export function decodeProtobufWire(
  bytes: Uint8Array,
  options?: { grpcFramed?: boolean },
): ProtoDecodeResult {
  if (bytes.length === 0) {
    return { ok: true, data: {} };
  }

  if (options?.grpcFramed && bytes.length >= 5) {
    const messages: Record<string, unknown>[] = [];
    let pos = 0;
    let validFrames = true;

    while (pos + 5 <= bytes.length) {
      const compressed = bytes[pos];
      if (compressed !== 0) {
        return {
          ok: false,
          error: "Compressed gRPC frame (switch to Hex view or download payload)",
        };
      }
      const view = new DataView(bytes.buffer, bytes.byteOffset + pos + 1, 4);
      const frameLen = view.getUint32(0, false);
      pos += 5;
      if (pos + frameLen > bytes.length) {
        validFrames = false;
        break;
      }
      const frameBytes = bytes.subarray(pos, pos + frameLen);
      pos += frameLen;
      const decoded = decodeMessage(frameBytes, 0, { fields: 0 });
      if (!decoded) {
        validFrames = false;
        break;
      }
      messages.push(decoded);
    }

    if (validFrames && pos === bytes.length && messages.length > 0) {
      return { ok: true, data: messages.length === 1 ? messages[0] : messages };
    }
  }

  const decoded = decodeMessage(bytes, 0, { fields: 0 });
  if (!decoded) {
    return {
      ok: false,
      error: "Unable to parse as valid Protobuf wire format (showing hex dump).",
    };
  }
  return { ok: true, data: decoded };
}

/** Format bytes as a classic offset + hex + ASCII dump. */
export function formatHexDump(
  bytes: Uint8Array,
  maxBytes: number = MAX_HEX_BYTES,
): string {
  const limit = Math.min(bytes.length, maxBytes);
  const lines: string[] = [];

  for (let offset = 0; offset < limit; offset += 16) {
    const hexPart: string[] = [];
    let asciiPart = "";
    for (let i = 0; i < 16; i++) {
      if (i === 8) hexPart.push("");
      if (offset + i < limit) {
        const b = bytes[offset + i];
        hexPart.push(b.toString(16).padStart(2, "0"));
        asciiPart += b >= 0x20 && b <= 0x7e ? String.fromCharCode(b) : ".";
      } else {
        hexPart.push("  ");
        asciiPart += " ";
      }
    }
    const addr = offset.toString(16).padStart(8, "0");
    lines.push(`${addr}  ${hexPart.join(" ")}  |${asciiPart}|`);
  }

  if (bytes.length > maxBytes) {
    lines.push(
      `... (${bytes.length - maxBytes} more bytes truncated — download to inspect the full payload)`,
    );
  }
  return lines.join("\n");
}
