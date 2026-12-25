import { Skeleton } from "@/components/ui/skeleton";

const WIDTHS = ["w-3/5", "w-2/5", "w-4/5", "w-1/2", "w-2/3", "w-1/3", "w-3/4", "w-1/2"];

/** Placeholder rows shaped like a stream, shown only if loading takes a moment. */
export function StreamSkeleton({ rows = 12 }: { rows?: number }) {
  return (
    <div aria-hidden="true" className="appear-late flex flex-1 flex-col overflow-hidden">
      <div className="border-b px-4 py-2">
        <Skeleton className="h-3 w-24" />
      </div>
      {Array.from({ length: rows }, (_, i) => (
        <div key={i} className="flex items-center gap-4 border-b border-border/60 px-4 py-2.5">
          <Skeleton className="h-3 w-16 shrink-0" />
          <Skeleton className="size-3.5 shrink-0 rounded-full" />
          <Skeleton className={`h-3 ${WIDTHS[i % WIDTHS.length]}`} />
        </div>
      ))}
    </div>
  );
}
