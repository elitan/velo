import { useState, type FormEvent } from "react";
import { api, type BranchView } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { formatDateTime } from "@/lib/format";
import { FormError } from "./confirm-dialog";

export const TTL_PRESETS = [
  { label: "1h", hours: 1 },
  { label: "6h", hours: 6 },
  { label: "24h", hours: 24 },
  { label: "7d", hours: 168 },
] as const;

/** `YYYY-MM-DDTHH:mm` in local time, as `datetime-local` inputs expect. */
function toLocalInput(date: Date): string {
  const local = new Date(date.getTime() - date.getTimezoneOffset() * 60_000);
  return local.toISOString().slice(0, 16);
}

export function ExpiryDialog({
  view,
  open,
  onOpenChange,
}: {
  view: BranchView;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const { id, slug, expiresAt } = view.branch;
  const [value, setValue] = useState(expiresAt ? toLocalInput(new Date(expiresAt)) : "");
  const [tooEarly, setTooEarly] = useState(false);
  const update = api.branches.updateExpiry.useMutation({
    onSuccess: (next) => {
      onOpenChange(false);
      const until = next.branch.expiresAt;
      toast.success(
        until ? `${slug} expires ${formatDateTime(until)}` : `${slug} no longer expires`,
      );
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    const at = new Date(value);
    // Also catches a time that can't be read.
    if (!(at.getTime() > Date.now())) {
      setTooEarly(true);
      return;
    }
    update.mutate({ id, expiresAt: at.toISOString() });
  }

  function change(next: string) {
    setTooEarly(false);
    setValue(next);
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <form onSubmit={submit} className="flex flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">Expiry for {slug}</DialogTitle>
            <DialogDescription>
              Kvist deletes the branch and its snapshots at this time. Branches with children are
              kept until the children are gone.
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <Label htmlFor="expiry-at">Delete at</Label>
            <Input
              id="expiry-at"
              type="datetime-local"
              max="9999-12-31T23:59"
              value={value}
              onChange={(event) => change(event.target.value)}
              className="font-mono"
              required
            />
            <div className="flex flex-wrap gap-2">
              {TTL_PRESETS.map(({ label, hours }) => (
                <Button
                  key={label}
                  type="button"
                  variant="outline"
                  size="xs"
                  onClick={() => change(toLocalInput(new Date(Date.now() + hours * 3_600_000)))}
                >
                  In {label}
                </Button>
              ))}
            </div>
          </div>
          <FormError
            message={tooEarly ? "Pick a time in the future." : update.error?.message}
          />
          <DialogFooter>
            {expiresAt ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="sm:mr-auto"
                disabled={update.isPending}
                onClick={() => update.mutate({ id })}
              >
                Remove expiry
              </Button>
            ) : null}
            <Button type="button" variant="outline" size="sm" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={update.isPending || value === ""}>
              {update.isPending ? "Saving…" : "Save expiry"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
