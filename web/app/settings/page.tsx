import { ApiKeysSection } from "@/components/velo/api-keys";
import { EngineConfigSection } from "@/components/velo/engine-config";
import { ProjectSettingsSection } from "@/components/velo/project-settings";
import { RestSnippets } from "@/components/velo/rest-snippets";
import { Page, PageHeader } from "@/components/velo/section";
import { useActiveProject, useAllBranches } from "@/components/velo/use-active-project";

export default function SettingsPage() {
  const { active } = useActiveProject();
  const child = useAllBranches().find(
    ({ branch }) => branch.projectId === active?.project.id && !branch.isRoot,
  );
  return (
    <Page>
      <title>API & Settings · Velo</title>
      <PageHeader
        title="API & Settings"
        description="Project settings, keys and examples for automating branches, and how this engine is configured."
      />
      {active ? <ProjectSettingsSection project={active.project} /> : null}
      <ApiKeysSection />
      <RestSnippets
        project={active?.project.slug ?? "default"}
        slug={child?.branch.slug ?? "pr-142"}
      />
      <EngineConfigSection />
    </Page>
  );
}
