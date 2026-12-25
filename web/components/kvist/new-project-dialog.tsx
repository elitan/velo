import { useState, type FormEvent } from "react";
import { api, navigate, refresh, type ProjectWalLevel } from "northstack";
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
import { Switch } from "@/components/ui/switch";
import { formatMs } from "@/lib/format";
import { FormError } from "./confirm-dialog";
import { Segmented } from "./segmented";
import { projectHref } from "./use-active-project";

const WAL_LEVEL_OPTIONS: ReadonlyArray<{ value: ProjectWalLevel; label: string }> = [
  { value: "replica", label: "replica (default)" },
  { value: "logical", label: "logical" },
];

export function NewProjectDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [name, setName] = useState("");
  const [seedDemoData, setSeedDemoData] = useState(true);
  const [walLevel, setWalLevel] = useState<ProjectWalLevel>("replica");
  const create = api.projects.create.useMutation({
    onSuccess: async ({ project, createMs }) => {
      await refresh();
      onOpenChange(false);
      navigate(projectHref("/", project.id));
      toast.success(`Created ${project.name} in ${formatMs(createMs)}`, {
        description: "The main branch is running and ready to branch from.",
      });
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    create.mutate({ name: name.trim(), seedDemoData, walLevel });
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <form onSubmit={submit} className="flex flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">New project</DialogTitle>
            <DialogDescription>
              A project is one Postgres cluster with a main branch you can fork from.
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <Label htmlFor="project-name">Name</Label>
            <Input
              id="project-name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              placeholder="Billing service"
              maxLength={63}
              autoComplete="off"
              autoFocus
              required
            />
          </div>
          <div className="flex flex-col gap-2">
            <Label id="project-wal-level-label">WAL level</Label>
            <Segmented
              aria-labelledby="project-wal-level-label"
              aria-describedby="project-wal-level-hint"
              value={walLevel}
              options={WAL_LEVEL_OPTIONS}
              onChange={setWalLevel}
            />
            <p id="project-wal-level-hint" className="text-xs text-muted-foreground">
              Inherited by every branch. Choose{" "}
              <code className="font-mono text-foreground">logical</code> for publications, CDC, or
              logical decoding.
            </p>
          </div>
          <div className="flex items-start justify-between gap-4">
            <div>
              <Label htmlFor="project-seed">Add demo data</Label>
              <p id="project-seed-hint" className="mt-1 text-xs text-muted-foreground">
                Two linked tables, workspaces and deployments, with 250 sample rows.
              </p>
            </div>
            <Switch
              id="project-seed"
              aria-describedby="project-seed-hint"
              checked={seedDemoData}
              onCheckedChange={setSeedDemoData}
            />
          </div>
          <FormError message={create.error?.message} />
          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={create.isPending || name.trim() === ""}>
              {create.isPending ? "Creating…" : "Create project"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
