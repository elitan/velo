/** Says that what's next to it updates on its own. */
export function LiveBadge({ title, children = "Live" }: { title: string; children?: string }) {
  return (
    <span
      title={title}
      className="inline-flex h-5 items-center gap-1.5 rounded-full border border-live/25 bg-live/10 px-2 text-xs font-medium whitespace-nowrap text-live tabular-nums"
    >
      <span aria-hidden="true" className="size-1.5 rounded-full bg-live" />
      {children}
    </span>
  );
}
