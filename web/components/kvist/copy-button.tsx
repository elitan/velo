import { useEffect, useRef, useState } from "react";
import { CheckIcon, CopyIcon } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { copyToClipboard } from "@/lib/clipboard";
import { cn } from "@/lib/utils";

const OFFER = "copy-offer";

/** `what` says whose it is: by now the user may be looking at something else. */
function offerCopy(text: string, what: string) {
  toast(`The ${what} is ready`, {
    id: OFFER,
    duration: 30_000,
    closeButton: true,
    action: { label: "Copy", onClick: () => void copyOffered(text, what) },
  });
}

async function copyOffered(text: string, what: string) {
  const { status } = await copyToClipboard(text);
  if (status === "copied") toast.success(`Copied the ${what}`);
  if (status === "blocked") toast.error(`Could not copy the ${what}`);
}

/**
 * Copies `value`, or what `value` loads when clicked. Icon-only by default; pass
 * `children` for a labelled button.
 */
export function CopyButton({
  value,
  label,
  owner,
  children,
  className,
}: {
  value: string | ((signal: AbortSignal) => Promise<string>);
  /** What gets copied, e.g. "connection URI". */
  label: string;
  /** Whose it is, such as a branch name. For messages about a `value` that loads. */
  owner?: string;
  children?: string;
  className?: string;
}) {
  const [copied, setCopied] = useState(false);
  const [isLoading, setIsLoading] = useState(false);
  const latestRun = useRef(0);
  const what = owner === undefined ? label : `${label} of ${owner}`;

  useEffect(
    function resetAfterCopy() {
      if (!copied) return;
      const timer = setTimeout(() => setCopied(false), 1500);
      return () => clearTimeout(timer);
    },
    [copied],
  );

  async function copy() {
    toast.dismiss(OFFER);
    const run = ++latestRun.current;
    setIsLoading(true);
    try {
      const result = await copyToClipboard(value);
      if (result.status === "copied") {
        setCopied(true);
      } else if (result.status === "blocked" && typeof value !== "string") {
        offerCopy(result.text, what);
      } else if (result.status === "blocked") {
        toast.error(`Could not copy the ${label}`, {
          description: "The browser blocked clipboard access. Select the text and copy it instead.",
        });
      }
    } catch (error) {
      toast.error(`Could not load the ${what}`, { description: (error as Error).message });
    } finally {
      // A second click asks again, for example when the first request hangs.
      if (run === latestRun.current) setIsLoading(false);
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
