import { useEffect, useRef, useState } from "react";
import { navigate, useSearchParams } from "northstack";

export const PAGE_SIZE = 50;

/**
 * Filters and the page of a list, kept in the URL: a link shows the same rows,
 * and going back does too. Setting a filter starts at the first page again.
 */
export function useUrlFilters() {
  const params = useSearchParams();
  const page = Math.max(1, Math.floor(Number(params.get("page"))) || 1);

  function set(changes: Record<string, string | undefined>) {
    // Ask the URL, not `params`: the page can still be rendering the last change.
    const next = new URLSearchParams(location.search);
    next.delete("page");
    for (const [key, value] of Object.entries(changes)) {
      if (value) next.set(key, value);
      else next.delete(key);
    }
    navigate(`?${next}`, { replace: true });
  }

  return { params, page, offset: (page - 1) * PAGE_SIZE, set };
}

/** Text for a search box that reaches the URL as `?q=` once you stop typing. */
export function useUrlSearch(delayMs = 200) {
  const { params, set } = useUrlFilters();
  const inUrl = params.get("q") ?? "";
  const [text, setText] = useState(inUrl);
  // What this box last put into the URL. The page follows later, once the new rows are there.
  const sent = useRef(inUrl);

  useEffect(
    function followUrl() {
      const now = new URLSearchParams(location.search).get("q") ?? "";
      if (now === sent.current) return;
      // Changed from outside, for example by "Clear filters".
      sent.current = now;
      setText(now);
    },
    [inUrl],
  );

  useEffect(
    function settle() {
      const query = text.trim();
      if (query === sent.current) return;
      const timer = setTimeout(() => {
        sent.current = query;
        set({ q: query });
      }, delayMs);
      return () => clearTimeout(timer);
    },
    [text],
  );

  return { text, setText, query: inUrl, settling: text.trim() !== inUrl };
}
