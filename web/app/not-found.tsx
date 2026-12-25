import { Button } from "@/components/ui/button";
import { Page } from "@/components/kvist/section";

export default function NotFoundPage() {
  return (
    <Page>
      <title>Not found · Kvist</title>
      <div className="flex max-w-prose flex-col items-start gap-3 py-12">
        <h1 className="text-xl font-semibold tracking-tight">Nothing here</h1>
        <p className="text-sm text-muted-foreground">
          The branch or page may have been deleted, or its expiry passed.
        </p>
        <Button size="sm" asChild>
          <a href="/">Go to branches</a>
        </Button>
      </div>
    </Page>
  );
}
