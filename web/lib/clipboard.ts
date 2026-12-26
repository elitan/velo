/** A text that takes longer to load than this isn't what the click was for any more. */
const LOAD_LIMIT_MS = 15_000;

export type CopyResult =
  | { status: "copied" }
  /** Somebody clicked another copy button since. */
  | { status: "superseded" }
  /** The browser didn't allow it. Often because the click was too long ago, so offer another. */
  | { status: "blocked"; text: string };

let latestClick = 0;

/**
 * Puts a text on the clipboard, or what `value` loads. Only the latest click counts:
 * an answer that comes in after another click must not replace what that one copied.
 * Throws when the text can't be loaded.
 */
export async function copyToClipboard(
  value: string | ((signal: AbortSignal) => Promise<string>),
  write: (text: string | Promise<string>) => Promise<void> = writeClipboard,
): Promise<CopyResult> {
  const click = ++latestClick;
  const isSuperseded = () => click !== latestClick;

  const loading = typeof value === "string" ? value : loadInTime(value);
  const written = write(
    typeof loading === "string"
      ? loading
      : loading.then((text) => {
          if (isSuperseded()) throw new Error("Another copy was started.");
          return text;
        }),
  );
  // Handled below, but only after the text itself has loaded.
  written.catch(() => {});

  let text: string;
  try {
    text = await loading;
  } catch (error) {
    if (isSuperseded()) return { status: "superseded" };
    throw error;
  }
  try {
    await written;
    return { status: "copied" };
  } catch {
    return isSuperseded() ? { status: "superseded" } : { status: "blocked", text };
  }
}

async function loadInTime(load: (signal: AbortSignal) => Promise<string>): Promise<string> {
  const abort = new AbortController();
  const timer = setTimeout(
    () => abort.abort(new Error("The server did not answer.")),
    LOAD_LIMIT_MS,
  );
  try {
    return await load(abort.signal);
  } finally {
    clearTimeout(timer);
  }
}

async function writeClipboard(value: string | Promise<string>): Promise<void> {
  if (navigator.clipboard) {
    if (typeof value === "string") return navigator.clipboard.writeText(value);
    // Safari only allows a write that starts during the click, so it gets the promise.
    const blob = value.then((text) => new Blob([text], { type: "text/plain" }));
    // A failure is also reported by `write`, and by the caller's own promise.
    blob.catch(() => {});
    return navigator.clipboard.write([new ClipboardItem({ "text/plain": blob })]);
  }
  const text = typeof value === "string" ? value : await value;
  // Plain-http hosts (common when self-hosting) have no async clipboard.
  const area = document.createElement("textarea");
  area.value = text;
  area.style.position = "fixed";
  area.style.opacity = "0";
  const host = document.querySelector("[role=dialog]") ?? document.body;
  host.appendChild(area);
  area.select();
  const ok = document.execCommand("copy");
  area.remove();
  if (!ok) throw new Error("copy failed");
}
