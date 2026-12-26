import { useState, type FormEvent } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { api, navigate, type ListProjectsOutput } from "northstack";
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
import { refreshUntil } from "@/lib/steady-query";
import { FormError } from "./confirm-dialog";
import { isBranchListed, projectHref } from "./use-active-project";

export function NewProjectDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const client = useQueryClient();
  const [name, setName] = useState("");
  const [seedDemoData, setSeedDemoData] = useState(true);
  const create = api.projects.create.useMutation({
    onSuccess: async ({ project, rootBranch, createMs }) => {
      await refreshUntil(client, () => {
        const list = client.getQueryData<ListProjectsOutput>(["projects", "list", null]);
        const isListed = list?.projects.some((p) => p.project.id === project.id) ?? false;
        return isListed && isBranchListed(client, rootBranch.id);
      });
      onOpenChange(false);
      navigate(projectHref("/", project.id));
      toast.success(`Created ${project.name} in ${formatMs(createMs)}`, {
        description: "The main branch is ready to fork in microseconds.",
      });
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    create.mutate({ name: name.trim(), seedDemoData });
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <form onSubmit={submit} className="flex flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">New project</DialogTitle>
            <DialogDescription>
              A project is one KvistDB CoW store with a main branch you can fork in microseconds.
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
