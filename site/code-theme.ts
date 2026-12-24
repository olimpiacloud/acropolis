const tone = (foreground: string, ...scope: string[]) => ({ scope, settings: { foreground } });

export const night = {
  name: "olimpia-night",
  type: "dark" as const,
  colors: { "editor.background": "#071638", "editor.foreground": "#d8e8fe" },
  tokenColors: [
    tone("#d8e8fe", "variable", "variable.parameter", "meta.embedded", "source"),
    tone("#7d92bd", "comment", "punctuation.definition.comment"),
    tone("#a5d6ff", "string", "punctuation.definition.string", "markup.inline.raw", "markup.raw"),
    tone("#58b0ff", "keyword", "storage", "storage.type", "storage.modifier", "keyword.control"),
    tone(
      "#ffffff",
      "entity.name.function",
      "support.function",
      "entity.name.command",
      "meta.function-call.generic",
      "markup.heading",
    ),
    tone(
      "#79c0ff",
      "constant",
      "constant.numeric",
      "constant.language",
      "constant.other.option",
      "variable.other.constant",
      "support.constant",
    ),
    tone(
      "#9cc2ff",
      "entity.name.tag",
      "support.type.property-name",
      "meta.object-literal.key",
      "entity.other.attribute-name",
      "variable.other.property",
      "entity.name.section",
    ),
    tone("#c4dcff", "entity.name.type", "entity.name.class", "support.type", "support.class"),
    tone("#9badd0", "punctuation", "meta.brace", "keyword.operator", "meta.separator"),
    tone("#7ee2a8", "markup.inserted", "punctuation.definition.inserted"),
    tone("#ff9a9a", "markup.deleted", "punctuation.definition.deleted"),
  ],
};
