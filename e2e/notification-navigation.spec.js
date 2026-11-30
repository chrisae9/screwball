import {expect, test} from "@playwright/test";
import {randomUUID} from "node:crypto";

test("returning to Games never inserts an alerts panel or prompts during a slow notification setup", async ({page, context}) => {
  await context.addInitScript(() => {
    const storage = window.sessionStorage;
    const count = key => storage.setItem(key, String(Number(storage.getItem(key)) + 1));
    // Persist permission across full navigations just like the installed app.
    Object.defineProperty(window, "Notification", {value: {
      get permission() { return storage.getItem("permission") || "default"; },
      requestPermission() {
        count("permissionRequests");
        sessionStorage.setItem("permission", "granted");
        return Promise.resolve("granted");
      }
    }});
    Object.defineProperty(window, "PushManager", {value:{}});
    const worker = new EventTarget();
    worker.getRegistration = async () => undefined;
    worker.register = async () => { count("registrations"); };
    worker.ready = Promise.resolve({pushManager:{getSubscription:async () => {
      count("pendingSubscriptions");
      return new Promise(() => {}); // Device or network is still busy when the user leaves.
    }}});
    Object.defineProperty(navigator, "serviceWorker", {value:worker});
    Object.defineProperty(navigator, "standalone", {value:true});
    if (location.pathname === "/") {
      const watch = new MutationObserver(() => {
        if (document.querySelector("#phone-alerts, #notif-enable, #install-guide")) count("promptFrames");
      });
      watch.observe(document,{childList:true,subtree:true,attributes:true});
    }
  });
  const user = "AlertNavigation" + randomUUID().slice(0,8);
  await page.request.post("/auth/register/begin", {data:{username:user}});
  await page.route("**/api/push/vapid-public-key",r=>r.fulfill({json:{public_key:"fixture"}}));
  await page.goto("/");
  const gamesReady = async () => {
    await expect(page).toHaveURL(/\/$/);
    await expect(page.getByRole("heading",{name:"Games",exact:true})).toBeVisible();
    await expect(page.locator('#phone-alerts, #notif-enable, #install-guide, script[src*="/settings.js"]')).toHaveCount(0);
  };
  await gamesReady();
  await page.getByRole("link",{name:"Settings",exact:true}).click();
  const enable = page.getByRole("button",{name:"Enable notifications"});
  await expect(enable).toBeEnabled();
  await enable.dblclick();
  await expect.poll(() => page.evaluate(() => sessionStorage.getItem("pendingSubscriptions"))).toBe("1");
  await page.goBack();
  await gamesReady();
  // Drive a persisted restoration too, including engines that disable bfcache in automation.
  await page.evaluate(() => {
    window.dispatchEvent(new PageTransitionEvent("pageshow",{persisted:true}));
    window.dispatchEvent(new Event("focus"));
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("online"));
  });
  await page.request.post("/settings/away",{form:{hours:"indefinite"},maxRedirects:0});
  const activity = page.waitForResponse(r=>r.url().endsWith("/api/activity"));
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await activity;
  await gamesReady();
  await page.getByRole("link",{name:"History",exact:true}).click();
  await page.goBack();
  await gamesReady();
  await page.getByRole("link",{name:"Leaderboard",exact:true}).click();
  await page.goBack();
  await gamesReady();
  const result = await page.evaluate(() => ["promptFrames","permissionRequests","registrations","pendingSubscriptions"]
    .map(key=> Number(sessionStorage.getItem(key))));
  expect(result).toEqual([0,1,1,1]);
});

test("a waiting player can opt in to turn alerts from the board without an automatic prompt", async ({page, context, request}) => {
  const suffix = randomUUID().slice(0, 8);
  const guest = "Alerts guest " + suffix;
  await context.request.post("/auth/register/begin", {data: {username: "Alerts host " + suffix}});
  await request.post("/auth/register/begin", {data: {username: guest}});
  const [opponent] = await (await context.request.get("/api/players?q=" + encodeURIComponent(guest))).json();
  const created = await context.request.post("/games", {form: {seat2: "invite:" + opponent.id}, maxRedirects: 0});
  expect(created.status()).toBe(303);
  const board = created.headers().location;
  expect((await request.post(board + "/join", {form: {}, maxRedirects: 0})).status()).toBe(303);

  await context.addInitScript(endpoint => {
    Object.defineProperty(window, "Notification", {value: {
      get permission() { return sessionStorage.getItem("permission") || "default"; },
      requestPermission() {
        sessionStorage.setItem("permission", "granted");
        return Promise.resolve("granted");
      },
    }});
    const sub = {
      endpoint,
      toJSON() { return {endpoint: this.endpoint, keys: {p256dh: "key", auth: "auth"}}; },
    };
    const worker = new EventTarget();
    const registration = {pushManager: {
      getSubscription: async () => sessionStorage.getItem("subscribed") ? sub : null,
      subscribe: async () => { sessionStorage.setItem("subscribed", "yes"); return sub; },
    }};
    worker.getRegistration = async () => registration;
    worker.register = async () => registration;
    worker.ready = Promise.resolve(registration);
    Object.defineProperty(navigator, "serviceWorker", {value: worker});
    Object.defineProperty(window, "PushManager", {value: {}});
  }, "https://push.example.test/board-opt-in-" + suffix);
  await page.route("**/api/push/vapid-public-key", route => route.fulfill({json: {public_key:"AQID"}}));

  await page.goto(board);
  const setup = page.getByRole("link", {name: "Set up turn alerts"});
  await expect(page.getByRole("button", {name: "Pass", exact: true})).toBeVisible();
  await expect(setup).toHaveCount(0);
  expect((await context.request.post(board + "/move", {data:{kind:"pass"}})).ok()).toBe(true);
  await expect(setup).toBeVisible();
  await setup.click();
  await expect(page).toHaveURL(/settings#notifications$/);
  await expect(page.locator("#notif-status")).toHaveText("Notifications are off.");
  await page.getByRole("button", {name: "Enable notifications"}).click();
  await expect(page.locator("#notif-status")).toHaveText("Notifications are on.");
  await page.goBack();
  await expect(page.locator(".rack")).toBeVisible();
  await expect(setup).toHaveCount(0);
});
