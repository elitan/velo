import { ApiKeysSection } from "@/components/kvist/api-keys";
import { EngineConfigSection } from "@/components/kvist/engine-config";
import { RestSnippets } from "@/components/kvist/rest-snippets";
import { Page, PageHeader } from "@/components/kvist/section";
import { useActiveProject } from "@/components/kvist/use-active-project";

export default function SettingsPage() {
  const { active } = useActiveProject();
  return (
    <Page>
      <title>API &amp; Settings · Kvist</title>
      <PageHeader
        title="API & Settings"
        description="Keys and examples for automating branches, and how this KvistDB server is configured."
      />
      <ApiKeysSection />
      <RestSnippets project={active?.project.slug ?? "default"} />
      <EngineConfigSection />
    </Page>
  );
}
