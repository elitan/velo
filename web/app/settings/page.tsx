import { ApiKeysSection } from "@/components/kvist/api-keys";
import { EngineConfigSection } from "@/components/kvist/engine-config";
import { ProjectSettingsSection } from "@/components/kvist/project-settings";
import { RestSnippets } from "@/components/kvist/rest-snippets";
import { Page, PageHeader } from "@/components/kvist/section";
import { useActiveProject } from "@/components/kvist/use-active-project";

export default function SettingsPage() {
  const { active } = useActiveProject();
  return (
    <Page>
      <title>API & Settings · Kvist</title>
      <PageHeader
        title="API & Settings"
        description="Project settings, keys and examples for automating branches, and how this engine is configured."
      />
      {active ? <ProjectSettingsSection project={active.project} /> : null}
      <ApiKeysSection />
      <RestSnippets project={active?.project.slug ?? "default"} />
      <EngineConfigSection />
    </Page>
  );
}
