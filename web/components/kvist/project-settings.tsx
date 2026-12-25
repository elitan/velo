import { useEffect, useState } from "react";
import { api, refresh, type Project, type ProjectWalLevel } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { plural } from "@/lib/format";
import { FormError } from "./confirm-dialog";
import { Section } from "./section";
import { Segmented } from "./segmented";

const WAL_LEVEL_OPTIONS: ReadonlyArray<{ value: ProjectWalLevel; label: string }> = [
  { value: "replica", label: "replica" },
  { value: "logical", label: "logical" },
];

export function ProjectSettingsSection({ project }: { project: Project }) {
  const [walLevel, setWalLevel] = useState<ProjectWalLevel>(project.walLevel);

  useEffect(() => {
    setWalLevel(project.walLevel);
  }, [project.id, project.walLevel]);

  const update = api.projects.updateWalLevel.useMutation({
    onSuccess: async ({ project: next, restartedBranches }) => {
      await refresh();
      toast.success(`Updated wal_level to ${next.walLevel}`, {
        description:
          restartedBranches > 0
            ? `Restarted ${plural(restartedBranches, "running branch", "running branches")} in ${next.name}.`
            : `New and woken branches in ${next.name} will use wal_level=${next.walLevel}.`,
      });
    },
  });

  const dirty = walLevel !== project.walLevel;

  return (
    <Section
      title={`Project settings · ${project.name}`}
      description="PostgreSQL settings stored on this project and inherited by every branch."
    >
      <div className="flex flex-col gap-4 p-4">
        <div className="flex flex-wrap items-start justify-between gap-4">
          <div className="flex flex-col gap-1">
            <p id="settings-wal-level-label" className="text-sm font-medium">
              WAL level (<code className="font-mono text-xs">wal_level</code>)
            </p>
            <p id="settings-wal-level-hint" className="max-w-xl text-xs text-muted-foreground">
              Use <code className="font-mono text-foreground">logical</code> for{" "}
              <code className="font-mono text-foreground">CREATE PUBLICATION</code>, Debezium, or
              other logical decoding tools. Changing this restarts running branches in this project.
            </p>
          </div>
          <div className="flex items-center gap-2">
            <Segmented
              aria-labelledby="settings-wal-level-label"
              aria-describedby="settings-wal-level-hint"
              value={walLevel}
              options={WAL_LEVEL_OPTIONS}
              onChange={setWalLevel}
              disabled={update.isPending}
            />
            <Button
              size="sm"
              disabled={!dirty || update.isPending}
              onClick={() => update.mutate({ id: project.id, walLevel })}
            >
              {update.isPending ? "Applying…" : "Save"}
            </Button>
          </div>
        </div>
        <FormError message={update.error?.message} />
      </div>
    </Section>
  );
}
