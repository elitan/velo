import { useEffect, useState } from "react";
import { CheckIcon, CopyIcon } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/utils";

async function writeClipboard(text: string): Promise<void> {
  if (navigator.clipboard) {
    await navigator.clipboard.writeText(text);
    return;
  }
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

/** Copies `value`. Icon-only by default; pass `children` for a labelled button. */
export function CopyButton({
  value,
  label,
  children,
  className,
}: {
  value: string;
  /** What gets copied, e.g. "connection URI". */
  label: string;
  children?: string;
  className?: string;
}) {
  const [copied, setCopied] = useState(false);

  useEffect(
    function resetAfterCopy() {
      if (!copied) return;
      const timer = setTimeout(() => setCopied(false), 1500);
      return () => clearTimeout(timer);
    },
    [copied],
  );

  async function copy() {
    try {
      await writeClipboard(value);
      setCopied(true);
    } catch {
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
          className={cn("text-muted-foreground hover:text-foreground", className)}
        >
          {icon}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{copied ? "Copied" : `Copy ${label}`}</TooltipContent>
    </Tooltip>
  );
}
