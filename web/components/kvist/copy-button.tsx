import { useEffect, useState } from "react";
import { CheckIcon, CopyIcon } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/utils";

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

/** Browsers only allow a copy shortly after a click, and loading the text may have taken longer. */
function offerCopy(text: string, label: string) {
  toast(`The ${label} is ready`, {
    id: `copy ${label}`,
    duration: Infinity,
    closeButton: true,
    action: {
      label: "Copy",
      onClick: () =>
        void writeClipboard(text).then(
          () => toast.success(`Copied the ${label}`),
          () => toast.error(`Could not copy the ${label}`),
        ),
    },
  });
}

/**
 * Copies `value`, or what `value` loads when clicked. Icon-only by default; pass
 * `children` for a labelled button.
 */
export function CopyButton({
  value,
  label,
  children,
  className,
}: {
  value: string | (() => Promise<string>);
  /** What gets copied, e.g. "connection URI". */
  label: string;
  children?: string;
  className?: string;
}) {
  const [copied, setCopied] = useState(false);
  const [isLoading, setIsLoading] = useState(false);

  useEffect(
    function resetAfterCopy() {
      if (!copied) return;
      const timer = setTimeout(() => setCopied(false), 1500);
      return () => clearTimeout(timer);
    },
    [copied],
  );

  async function copy() {
    if (isLoading) return;
    const text = typeof value === "string" ? value : value();
    const written = writeClipboard(text);
    // Handled below, but only after the text itself has loaded.
    written.catch(() => {});
    setIsLoading(true);
    let loaded: string;
    try {
      loaded = await text;
    } catch (error) {
      toast.error(`Could not load the ${label}`, { description: (error as Error).message });
      return;
    } finally {
      setIsLoading(false);
    }
    try {
      await written;
      setCopied(true);
    } catch {
      if (typeof value !== "string") return offerCopy(loaded, label);
      toast.error(`Could not copy the ${label}`, {
        description: "The browser blocked clipboard access. Select the text and copy it instead.",
      });
    }
  }

  const icon = copied ? <CheckIcon className="text-live" /> : <CopyIcon />;
  if (children) {
    return (
      <Button type="button" variant="outline" size="sm" onClick={copy} className={className}>
        {icon}
        {copied ? "Copied" : children}
      </Button>
    );
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          onClick={copy}
          aria-label={`Copy ${label}`}
          aria-busy={isLoading}
          className={cn(
            "text-muted-foreground hover:text-foreground aria-busy:animate-pulse",
            className,
          )}
        >
          {icon}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{copied ? "Copied" : `Copy ${label}`}</TooltipContent>
    </Tooltip>
  );
}
