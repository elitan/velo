import { useState, type FormEvent } from "react";
import { api, type Backup } from "northstack";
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
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { formatBytes, formatMs, formatSavings, plural } from "@/lib/format";
import { FormError } from "./confirm-dialog";
import { StatusDot } from "./status";
import { useAllBranches } from "./use-active-project";

export function toastBackedUp(backup: Backup) {
  if (backup.status === "running") {
    toast.info(`Still backing up ${backup.branchSlug}`, {
      description: "It goes on in the background. The backup vault shows when it is done.",
    });
    return;
  }
  const saved = formatSavings(backup.compressedBytes, backup.logicalBytes);
  toast.success(`Backed up ${backup.branchSlug} in ${formatMs(backup.durationMs)}`, {
    description: [
      `${formatBytes(backup.compressedBytes)} compressed from ${formatBytes(backup.logicalBytes)}`,
      saved,
    ]
      .filter(Boolean)
      .join(", "),
  });
}

export function CreateBackupDialog({
  projectId,
  open,
  onOpenChange,
}: {
  projectId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const branches = useAllBranches().filter((b) => b.branch.projectId === projectId);
  const { backupRetentionDays } = api.backups.getPolicy.useQuery({ projectId });
  const [name, setName] = useState("");
  const [branchId, setBranchId] = useState(branches.find((b) => b.branch.isRoot)?.branch.id ?? "");
  const [pinned, setPinned] = useState(false);
  const create = api.backups.create.useMutation({
    onSuccess: ({ backup }) => {
      onOpenChange(false);
      toastBackedUp(backup);
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    create.mutate({
      projectId,
      branchId: branchId || undefined,
      name: name.trim() || undefined,
      pinned,
    });
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <form onSubmit={submit} className="flex min-w-0 flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">Back up now</DialogTitle>
            <DialogDescription>
              A full compressed copy that stands on its own, even if the branch is deleted.
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <Label htmlFor="backup-name">
              Name <span className="font-normal text-muted-foreground">(optional)</span>
            </Label>
            <Input
              id="backup-name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              placeholder="before-v2-launch"
              maxLength={80}
              autoComplete="off"
              autoFocus
            />
          </div>
          <div className="flex flex-col gap-2">
            <Label htmlFor="backup-branch">Branch</Label>
            <Select value={branchId} onValueChange={setBranchId}>
              <SelectTrigger id="backup-branch" className="w-full">
                <SelectValue placeholder="Choose a branch" />
              </SelectTrigger>
              <SelectContent position="popper">
                {branches.map(({ branch }) => (
                  <SelectItem key={branch.id} value={branch.id}>
                    <StatusDot status={branch.status} />
                    {branch.name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <div className="flex items-start justify-between gap-4">
            <div>
              <Label htmlFor="backup-pin">Pin this backup</Label>
              <p id="backup-pin-hint" className="mt-1 text-xs text-muted-foreground">
                {pinned || backupRetentionDays === 0
                  ? "Kept until you delete it."
                  : `Deleted after ${plural(backupRetentionDays, "day")} unless pinned.`}
              </p>
            </div>
            <Switch
              id="backup-pin"
              aria-describedby="backup-pin-hint"
              checked={pinned}
              onCheckedChange={setPinned}
            />
          </div>
          <FormError message={create.error?.message} />
          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={create.isPending}>
              {create.isPending ? "Backing up…" : "Back up now"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
