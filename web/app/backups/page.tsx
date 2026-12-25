import { BackupPolicyCard } from "@/components/kvist/backup-policy";
import { BackupVault } from "@/components/kvist/backup-vault";
import { NoProject } from "@/components/kvist/no-project";
import { PitrPanel } from "@/components/kvist/pitr-panel";
import { Page, PageHeader } from "@/components/kvist/section";
import { useActiveProject } from "@/components/kvist/use-active-project";

export default function BackupsPage() {
  const { active } = useActiveProject();
  const project = active?.project;
  const rootSlug = active?.rootBranch?.slug ?? "main";

  return (
    <Page>
      <title>Backups & PITR · Kvist</title>
      <PageHeader
        title="Backups & PITR"
        description={
          project
            ? `Get any earlier state of ${project.name} back. Recovering to a new branch never changes ${rootSlug}.`
            : undefined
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
      ) : (
        <NoProject>Kvist starts keeping its history right away, so you can always go back.</NoProject>
      )}
    </Page>
  );
}
