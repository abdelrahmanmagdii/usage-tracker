import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ExternalLink } from "lucide-react";
import { CURSOR_KEYS_URL, asKeyStatus, errorText, keyView, type CursorKeyStatus } from "../lib/cursorKey";

const inTauri = () => "__TAURI_INTERNALS__" in window;

function openKeyPage() {
  if (inTauri()) void invoke("open_post_url", { url: CURSOR_KEYS_URL }).catch(() => undefined);
  else window.open(CURSOR_KEYS_URL, "_blank", "noopener");
}

/** The personal API key the Cursor meter reads usage with. The key goes to
 * the backend once, on Save, and is never shown again. */
export function CursorKeySetting() {
  const [status, setStatus] = useState<CursorKeyStatus | null>(null);
  const [draft, setDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    void invoke("cursor_api_key_status")
      .then((value) => {
        if (active) setStatus(asKeyStatus(value));
      })
      .catch(() => {
        if (active) setStatus({ saved: false, fromEnvironment: false });
      });
    return () => {
      active = false;
    };
  }, []);

  const run = async (command: string, args: Record<string, unknown> | undefined, fallback: string) => {
    setBusy(true);
    setError(null);
    try {
      await invoke(command, args);
      setDraft("");
      setStatus(asKeyStatus(await invoke("cursor_api_key_status")));
    } catch (reason) {
      setError(errorText(reason, fallback));
    } finally {
      setBusy(false);
    }
  };
  const save = () => {
    if (!busy && draft.trim()) void run("set_cursor_api_key", { key: draft }, "Could not save the API key.");
  };
  const remove = () => void run("clear_cursor_api_key", undefined, "Could not remove the API key.");

  if (!status) return null;
  const view = keyView(status);
  if (view === "environment") {
    return <p className="setting-hint" role="status">Using CURSOR_API_KEY from the environment</p>;
  }
  if (view === "saved") {
    return (
      <div className="cursor-key">
        <p className="setting-hint" role="status">API key saved</p>
        <div className="setting-actions">
          <button className="secondary-button" disabled={busy} onClick={remove}>
            Remove
          </button>
        </div>
        {error ? <p className="setting-hint is-warning" role="alert">{error}</p> : null}
      </div>
    );
  }
  return (
    <div className="cursor-key">
      <label className="account-field">
        <span>Cursor API key</span>
        <input
          type="password"
          value={draft}
          placeholder="crsr_…"
          autoComplete="off"
          spellCheck={false}
          disabled={busy}
          onChange={(event) => {
            setDraft(event.target.value);
            setError(null);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter") {
              event.preventDefault();
              save();
            }
          }}
        />
      </label>
      {error ? <p className="setting-hint is-warning" role="alert">{error}</p> : null}
      <div className="setting-actions">
        <button className="secondary-button" disabled={busy || !draft.trim()} onClick={save}>
          Save
        </button>
        <button className="secondary-button" onClick={openKeyPage}>
          <ExternalLink size={13} aria-hidden="true" /> Create a key
        </button>
      </div>
      <p className="setting-hint">
        Create a personal key on the User tab with the “Sign in to the Grok Build CLI and SDK”
        permission. UsageBar keeps it in a file only your account can read.
      </p>
    </div>
  );
}
