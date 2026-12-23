// Needs the form that fixtures/desktop builds: TAPIFY_FORM="/tmp/Tapify Form.app" node --test js/desktop.test.ts
import assert from "node:assert/strict";
import { App } from "./index.ts";
import { test as nodeTest } from "node:test";

const form = process.env.TAPIFY_FORM;

nodeTest("desktop form", { skip: !form && "set TAPIFY_FORM" }, async () => {
  const app = new App("desktop");
  try {
    await app.open(form!);
    await app.fill("Name", "Jane");
    await app.type(" Doe");
    await app.expectValue("#name", "=", "Jane Doe");
    await app.tap("Agree");
    await app.expectValue("#agree", "=", "1");
    await app.select("#bank", "Beta");
    await app.expectValue("#bank", "=", "Beta");
    await app.tap("Send");
    await app.expectVisible("Sent Jane Doe to Beta agreed");
    await app.press("Mod+T");
    await app.expectVisible("Stamped");
    await app.scrollUntilVisible("Row 60");
    await assert.rejects(app.tap(".css"), /#id/);
  } finally {
    await app.close();
  }
});

nodeTest("two windows of one app at once", { skip: !form && "set TAPIFY_FORM" }, async () => {
  const main = new App("desktop");
  await main.open(form!);
  await main.menu("File > New");
  const drive = async (title: string, name: string) => {
    const app = new App(`desktop:${form}`);
    try {
      await app.inWindow(title);
      for (let i = 0; i < 3; i++) {
        await app.fill("#name", `${name}${i}`);
        await app.tap("Send");
        await app.expectVisible(`Sent ${name}${i} to`);
        await app.press("Mod+T");
        await app.expectVisible("Stamped");
      }
    } finally {
      await app.close();
    }
  };
  try {
    await Promise.all([drive("Tapify Form", "a"), drive("Tapify Form 2", "b")]);
  } finally {
    await main.close();
  }
});

nodeTest("a dialog as the chosen window", { skip: process.platform !== "win32" ? "only Windows dialogs have the owner's app and a title" : !form && "set TAPIFY_FORM" }, async () => {
  const app = new App("desktop");
  try {
    await app.open(form!);
    await app.tap("Ask");
    await app.expectVisible("Really?");
    await app.inWindow("Ask");
    await app.expectVisible("Really?");
    await app.tap("#7");
    await app.inWindow();
    await app.expectVisible("Said no");
  } finally {
    await app.close();
  }
});
