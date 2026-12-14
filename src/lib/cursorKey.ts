/** Where a personal Cursor (Grok Build) API key is made. The backend's link
 * opener allows this one page. */
export const CURSOR_KEYS_URL = "https://grok.com/dashboard/api-keys";

export const INVALID_KEY_MESSAGE = "That does not look like an API key.";

/** What `cursor_api_key_status` reports. Never the key itself. */
export type CursorKeyStatus = { saved: boolean; fromEnvironment: boolean };

export function asKeyStatus(value: unknown): CursorKeyStatus {
  const record = typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
  return { saved: record.saved === true, fromEnvironment: record.fromEnvironment === true };
}

/** Which form Settings shows: the environment key wins over a saved one. */
export function keyView(status: CursorKeyStatus): "environment" | "saved" | "missing" {
  if (status.fromEnvironment) return "environment";
  return status.saved ? "saved" : "missing";
}

/** The backend's rule (`cursor::parse_key`), for the simulator: 1 to 512
 * printable ASCII characters with no whitespace, after trimming. */
export function isValidKey(raw: string): boolean {
  const key = raw.trim();
  return key.length > 0 && key.length <= 512 && /^[\x21-\x7e]+$/.test(key);
}

/** An invoke rejection as text, or `fallback`. */
export function errorText(reason: unknown, fallback: string): string {
  return typeof reason === "string" && reason ? reason : fallback;
}
