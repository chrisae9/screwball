import { test, expect } from "@playwright/test";
import { randomUUID } from "node:crypto";

test("a new player can preview priced finishes and manage their Classic board across sessions", async ({ page, browser, baseURL }) => {
  const username = "Tile" + randomUUID().slice(0, 8);
  expect((await page.request.post("/auth/register/begin", { data: { username, display_name: username } })).ok()).toBe(true);
  await page.goto("/");
  await page.locator(".primary-menu").getByRole("link", { name: "Shop" }).click();
  await expect(page.locator(".coin-balance")).toContainText("0 coins");
  await expect(page.locator(".shop-card")).toHaveCount(54);
  const achievements = page.locator("#achievements");
  await expect(achievements.locator(".shop-card")).toHaveCount(35);
  await expect(achievements.locator("header")).toContainText("0 of 35 earned");
  const featured = page.locator(".shop-feature");
  await expect(featured).toHaveCount(2);
  const featuredName = await featured.first().getByRole("heading").innerText();
  await featured.first().click();
  await expect(page.getByRole("heading", {name: featuredName, exact:true})).toBeVisible();
  await page.goto("/shop");
  const shelves = page.getByRole("navigation", {name:"Browse finishes"});
  await shelves.getByRole("link", {name:"Winter holidays"}).click();
  await expect(page.locator(".shop-card")).toHaveCount(4);
  await page.locator("#finish-peppermint").click();
  await expect(page.locator(".mini-board [data-tile-style=peppermint]").first()).toBeVisible();
  await page.getByRole("link", {name:"‹ Winter holidays"}).click();
  await expect(shelves.getByRole("link", {name:"Winter holidays"})).toHaveAttribute("aria-current", "page");
  await shelves.getByRole("link", {name:"Coin unlocks"}).click();
  await expect(page.locator(".shop-card")).toHaveCount(18);
  await expect(page.locator("#finish-classic")).toHaveCount(0);
  await shelves.getByRole("link", {name:"Achievements"}).click();
  await expect(page.locator(".shop-card")).toHaveCount(35);
  const tabs = page.getByRole("navigation", {name:"Shop views"});
  await tabs.getByRole("link", {name:"My collection"}).click();
  await expect(page.locator(".shop-card")).toHaveCount(1);
  await tabs.getByRole("link", {name:"Shop",exact:true}).click();
  await page.locator('a.shop-card[href="/shop?item=cobalt"]').click();
  await expect(page.getByRole("heading", { name: "Cobalt Enamel" })).toBeVisible();
  await expect(page.locator(".mini-board > *")).toHaveCount(15);
  const tile = await page.locator(".mini-board .sample-tile").first().boundingBox();
  expect(Math.abs(tile.width - tile.height)).toBeLessThan(1);
  await expect(page.locator(".unlock-rule")).toContainText("Earn 50 more");
  await expect(page.locator('form input[name="item"][value="cobalt"]')).toHaveCount(0);
  await page.getByRole("link", { name: "‹ Tile Shop" }).click();
  await page.getByRole("link", {name:"My collection"}).click();
  await expect(page.locator(".shop-card")).toHaveCount(1);
  await page.getByRole("button", { name: "Use Classic on board" }).click();
  await expect(page.getByRole("button", { name: "Use player colors" })).toBeVisible();

  const second = await browser.newContext({baseURL});
  try {
    expect((await second.request.post("/auth/login/begin", { data: {username} })).ok()).toBe(true);
    const other = await second.newPage();
    await other.goto("/shop?tab=collection");
    await expect(other.locator('a.shop-card[href*="item=classic"]')).toContainText("Equipped");
    await expect(other.getByRole("button", { name: "Use player colors" })).toBeVisible();
    await other.goto("/shop?item=obsidian");
    await expect(other.locator(".unlock-rule")).toContainText("Earn 100 more");
    const denied = await second.request.post("/shop", { form: { action:"buy", item:"obsidian" } });
    expect(denied.status()).toBe(422);
    expect(await denied.text()).toContain("You need more coins");
    await other.goto("/shop?item=bingo");
    await expect(other.locator(".unlock-rule")).toContainText("Play all 7 tiles");
    await other.locator(".primary-menu").getByRole("link", { name: "Games", exact: true }).click();
    await expect(other).toHaveURL(new URL("/", baseURL).href);
  } finally {
    await second.close();
  }
});
