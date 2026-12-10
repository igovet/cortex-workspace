import { expect, it } from "vitest";
import { suggestsEdit } from "../src/result-questions";

it("only a statement that asks for an edit suggests drafting changes", () => {
  expect(suggestsEdit("Can you fix it?")).toBe(false);
  expect(suggestsEdit("Please fix the label")).toBe(true);
  expect(suggestsEdit("Пожалуйста, исправь заголовок")).toBe(true);
  expect(suggestsEdit("Можешь исправить заголовок?")).toBe(false);
  expect(suggestsEdit("What does this change?")).toBe(false);
});
