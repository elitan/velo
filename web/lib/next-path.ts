/**
 * Where to go after signing in: `?next=` if it is a page of this site, or the home page. Browsers
 * read `//host` and `/\host` as another site, so ask the URL parser instead of looking at the text.
 */
export function nextPath(search: string, origin: string): string {
  const next = new URLSearchParams(search).get("next");
  if (!next) return "/";
  try {
    const url = new URL(next, origin);
    // A path can start with two slashes too, and would be read as a host the next time.
    if (url.origin !== new URL(origin).origin || url.pathname.startsWith("//")) return "/";
    if (url.pathname === "/login") return "/";
    return url.pathname + url.search + url.hash;
  } catch {
    return "/";
  }
}
