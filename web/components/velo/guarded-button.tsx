import type { ComponentProps } from "react";
import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/utils";

/**
 * A button that can be blocked for a reason. It stays focusable while blocked,
 * so the reason can be read with a mouse, a keyboard or a screen reader.
 */
export function GuardedButton({
  blockedReason,
  onClick,
  className,
  ...props
}: ComponentProps<typeof Button> & { blockedReason?: string }) {
  if (!blockedReason) return <Button {...props} onClick={onClick} className={className} />;
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          {...props}
          disabled={false}
          aria-disabled="true"
          onClick={(event) => event.preventDefault()}
          className={cn(
            className,
            "!cursor-not-allowed opacity-50 hover:bg-transparent hover:text-muted-foreground dark:hover:bg-transparent",
          )}
        />
      </TooltipTrigger>
      <TooltipContent>{blockedReason}</TooltipContent>
    </Tooltip>
  );
}
