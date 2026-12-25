import { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { SearchIcon } from "lucide-react";
import { cn } from "@/lib/utils";

export type SearchItem = {
  id: string;
  content: ReactNode;
  onSelect: () => void;
};
export type SearchGroup = { heading: string; items: SearchItem[] };

/** True when every word of the query appears somewhere in the text. */
export function matches(query: string, ...text: string[]): boolean {
  const haystack = text.join(" ").toLowerCase();
  return query
    .toLowerCase()
    .split(/\s+/)
    .every((word) => haystack.includes(word));
}

/**
 * A search box over grouped choices. Focus stays in the box while the arrow
 * keys move the highlight, so you can keep typing.
 */
export function SearchList({
  label,
  placeholder,
  groupsFor,
  startAt,
  empty,
  className,
  footer,
}: {
  label: string;
  placeholder: string;
  groupsFor: (query: string) => SearchGroup[];
  /** The item highlighted before you type. */
  startAt?: string;
  empty: (query: string) => ReactNode;
  className?: string;
  footer?: ReactNode;
}) {
  const baseId = useId();
  const [query, setQuery] = useState("");
  const [activeId, setActiveId] = useState(startAt);
  const listRef = useRef<HTMLDivElement>(null);

  const groups = groupsFor(query.trim()).filter((group) => group.items.length > 0);
  const items = groups.flatMap((group) => group.items);
  const active = items.find((item) => item.id === activeId) ?? items[0];
  const optionId = (id: string) => `${baseId}-${id}`;

  function reveal(id: string | undefined, block: ScrollLogicalPosition) {
    if (id) document.getElementById(optionId(id))?.scrollIntoView({ block });
  }

  // Open with the current choice in view.
  useEffect(() => reveal(startAt, "center"), []);

  function move(step: number) {
    if (items.length === 0) return;
    const at = active ? items.indexOf(active) : -1;
    const next = items[(at + step + items.length) % items.length];
    setActiveId(next?.id);
    reveal(next?.id, "nearest");
  }

  function onKeyDown(event: KeyboardEvent) {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "ArrowDown") move(1);
    else if (event.key === "ArrowUp") move(-1);
    else if (event.key === "Enter") active?.onSelect();
    else return;
    event.preventDefault();
  }

  return (
    <div className={cn("flex min-h-0 flex-col", className)}>
      <div className="flex h-11 shrink-0 items-center gap-2 border-b px-3">
        <SearchIcon aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
        <input
          role="combobox"
          aria-label={label}
          aria-expanded="true"
          aria-controls={`${baseId}-list`}
          aria-activedescendant={active ? optionId(active.id) : undefined}
          aria-autocomplete="list"
          autoFocus
          autoComplete="off"
          autoCorrect="off"
          spellCheck={false}
          value={query}
          placeholder={placeholder}
          onChange={(event) => {
            setQuery(event.target.value);
            setActiveId(undefined);
            listRef.current?.scrollTo({ top: 0 });
          }}
          onKeyDown={onKeyDown}
          className="h-full min-w-0 flex-1 bg-transparent text-base outline-none placeholder:text-muted-foreground md:text-sm"
        />
      </div>
      <div
        ref={listRef}
        id={`${baseId}-list`}
        role="listbox"
        aria-label={label}
        className="min-h-0 flex-1 scroll-py-8 overflow-y-auto overscroll-contain p-1"
      >
        {groups.map((group) => (
          <div key={group.heading} role="group" aria-label={group.heading} className="pb-1">
            <p aria-hidden="true" className="px-2 pt-2 pb-1 text-xs text-muted-foreground">
              {group.heading}
            </p>
            {group.items.map((item) => (
              <div
                key={item.id}
                id={optionId(item.id)}
                role="option"
                aria-selected={item === active}
                // Move, not enter: scrolling under a still pointer must not steal the highlight.
                onPointerMove={() => item !== active && setActiveId(item.id)}
                onPointerDown={(event) => event.preventDefault()}
                onClick={item.onSelect}
                className="flex min-h-8 cursor-pointer items-center gap-2.5 rounded-sm px-2 py-1 text-sm aria-selected:bg-accent aria-selected:text-accent-foreground [&_svg]:size-4 [&_svg]:shrink-0"
              >
                {item.content}
              </div>
            ))}
          </div>
        ))}
        {items.length === 0 ? (
          <p role="status" className="px-2 py-6 text-center text-sm text-muted-foreground">
            {empty(query.trim())}
          </p>
        ) : null}
      </div>
      {footer}
    </div>
  );
}
