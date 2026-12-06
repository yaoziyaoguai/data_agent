import { memo } from "react";
import { MarkdownContent } from "../../shared/MarkdownContent.tsx";
import type { ObjectReferenceLabels } from "../../shared/markdown-object-references.ts";

const emptySavedSql: string[] = [];

export const AssistantMessage = memo(function AssistantMessage({
  text,
  savedSql = emptySavedSql,
  objectReferences,
}: {
  text: string;
  savedSql?: string[];
  objectReferences?: ObjectReferenceLabels;
}) {
  return <MarkdownContent text={text} className="assistant-markdown" savedSql={savedSql} objectReferences={objectReferences} compactResults />;
});
