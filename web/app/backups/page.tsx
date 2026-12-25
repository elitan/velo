import { BackupPolicyCard } from "@/components/velo/backup-policy";
import { BackupVault } from "@/components/velo/backup-vault";
import { PitrPanel } from "@/components/velo/pitr-panel";
import { Page, PageHeader } from "@/components/velo/section";
import { useActiveProject } from "@/components/velo/use-active-project";

export default function BackupsPage() {
  const { active } = useActiveProject();
  const project = active?.project;
  const rootSlug = active?.rootBranch?.slug ?? "main";

  return (
    <Page>
      <title>Backups & PITR · Velo</title>
      <PageHeader
        title="Backups & PITR"
        description={
          project
            ? `Get any earlier state of ${project.name} back. Recovering to a new branch never changes ${rootSlug}.`
            : "Create a project first. Its backups and recovery history show up here."
        }
      />
      {project ? (
        <div key={project.id} className="flex flex-col gap-6">
          <PitrPanel
            projectId={project.id}
            rootId={active.rootBranch?.id}
            rootSlug={rootSlug}
          />
          <BackupVault projectId={project.id} />
          <BackupPolicyCard projectId={project.id} rootSlug={rootSlug} />
        </div>
      ) : null}
    </Page>
  );
}
