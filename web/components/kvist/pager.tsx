import { ChevronLeftIcon, ChevronRightIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { formatCount, plural } from "@/lib/format";
import { PAGE_SIZE, useUrlFilters } from "./use-url-filters";

/** `51–100 of 312 events`, with buttons for the pages around it. */
export function Pager({ shown, total, noun }: { shown: number; total: number; noun: string }) {
  const { page, offset, set } = useUrlFilters();
  const go = (to: number) => set({ page: to > 1 ? String(to) : undefined });
  const isPaged = total > PAGE_SIZE || page > 1;
  return (
    <div className="flex items-center gap-2">
      <p role="status">
        {isPaged && shown > 0
          ? `${formatCount(offset + 1)}–${formatCount(offset + shown)} of ${plural(total, noun)}`
          : plural(total, noun)}
      </p>
      {isPaged ? (
        <nav aria-label="Pages" className="flex">
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label="Newer"
            disabled={page === 1}
            onClick={() => go(page - 1)}
          >
            <ChevronLeftIcon />
          </Button>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label="Older"
            disabled={offset + shown >= total}
            onClick={() => go(page + 1)}
          >
            <ChevronRightIcon />
          </Button>
        </nav>
      ) : null}
    </div>
  );
}
