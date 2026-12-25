import type { ErrorProps } from "northstack";
import { Button } from "@/components/ui/button";
import { Page } from "@/components/kvist/section";

export default function ErrorPage({ error, retry }: ErrorProps) {
  return (
    <Page>
      <title>Error · Kvist</title>
      <div className="flex max-w-prose flex-col items-start gap-3 py-12">
        <h1 className="text-xl font-semibold tracking-tight">This page could not load</h1>
        <p role="alert" className="font-mono text-sm break-words text-muted-foreground">
          {error.message}
        </p>
        <Button size="sm" onClick={retry}>
          Try again
        </Button>
      </div>
    </Page>
  );
}
