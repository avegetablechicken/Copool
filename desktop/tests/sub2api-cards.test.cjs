const { test } = require("node:test");
const assert = require("node:assert/strict");
const P = require("../ui/presentation.js");
test("Sub2api cards group by the provider the core names, even before the provider list knows them", () => {
  const { Providers } = require("../ui/controllers.js");
  const providerControllers = {
    claude: new Providers(null, "claude"),
    codex: new Providers(null, "codex"),
    antigravity: new Providers(null, "antigravity"),
  };
  // Read before card 2 was synced.
  providerControllers.claude.persisted = [
    { id: "srv", name: "myServer", cachedAccounts: [{ id: 1 }] },
  ];
  providerControllers.codex.persisted = [{ id: "team-a", name: "Team-A", cachedAccounts: [] }];
  providerControllers.antigravity.persisted = [
    { id: "0b9e-4f1a", name: "Relay", cachedAccounts: [] },
  ];
  // A card's refresh key names its provider (refresh_plan.rs); the app
  // never reads the card's id for it.
  const card = (provider) => ({ id: "any", sourceTag: "SUB2API", providerKind: "sub2api", refresh: { key: `sub2api:${provider}`, seconds: 300 } });
  assert.equal(P.providerKey(card("srv")), "srv");
  assert.equal(providerControllers.claude.cardTitle(card("srv")), "myServer");
  assert.equal(P.providerKey({ id: "claude-sub2api-srv-2", refresh: { key: "claude-sub2api-srv-2" } }), null);
  assert.equal(P.providerKey({ id: "claude-sub2api-srv-2" }), null);
  // Codex's cards name their provider by its id too, in any case.
  assert.equal(P.providerKey(card("team-a")), "team-a");
  assert.equal(providerControllers.codex.cardTitle(card("team-a")), "Team-A");
  assert.equal(providerControllers.codex.cardTitle(card("TEAM-A")), "Team-A");
  // An unknown provider still groups, under its id.
  assert.equal(providerControllers.codex.cardTitle(card("gone")), "gone");
  // Dashes and all.
  assert.equal(P.providerKey(card("0b9e-4f1a")), "0b9e-4f1a");
  assert.equal(providerControllers.antigravity.cardTitle(card("0b9e-4f1a")), "Relay");
  // A card of no provider is titled as Sub2api's.
  assert.equal(providerControllers.claude.cardTitle({ id: "x", refresh: { key: "x" } }), "Sub2api");
});
test("Antigravity's Sub2api form keeps agy's key out and its password secret", () => {
  const { Providers } = require("../ui/controllers.js");
  const providers = new Providers(null, "antigravity");
  assert.deepEqual(
    providers.fields().map(({ key }) => key),
    ["name", "baseURL", "apiKeyVariable", "adminBaseURL", "username", "password"],
  );
  // The key's variable is a name, shown as saved; the key is never asked.
  assert.deepEqual(providers.form.secrets, ["password"]);
  const id = providers.add();
  assert.equal(providers.providers.get(id).baseURL, "");
  assert.equal(providers.providers.get(id).apiKeyVariable, "");
  const saved = { id: "p", name: "Relay", apiKeyVariable: "RELAY_KEY", password: "" };
  assert.equal(providers.draft(saved).apiKeyVariable, "RELAY_KEY");
  assert.equal(providers.key({ id: "p", name: "Relay" }), "p");
  assert.equal(providers.name({ id: "p", name: "Relay" }), "Relay");
});

test("Codex's Sub2api form gives its address, or names the Codex configuration's provider, and keeps its password secret", () => {
  const { Providers } = require("../ui/controllers.js");
  const providers = new Providers(null, "codex");
  assert.deepEqual(providers.modes(), ["address", "config"]);
  // A new one is given by its address, as the other pools' are.
  const id = providers.add();
  const draft = providers.providers.get(id);
  assert.equal(providers.mode(draft), "address");
  assert.deepEqual(
    providers.fields(draft).map(({ key, label }) => [key, label]),
    [["name", "settings.sub2api.codex_name"], ["baseURL", "settings.sub2api.codex_base_url"],
      ["apiKeyVariable", "settings.sub2api.codex_api_key_variable"],
      ["adminBaseURL", "settings.sub2api.admin_base_url"],
      ["username", "settings.sub2api.username"], ["password", "settings.sub2api.password"]],
  );
  assert.equal(providers.fields(draft)[3].placeholder, "settings.sub2api.admin_base_url_placeholder");
  // One saved before there was a choice names its `config.toml` provider,
  // from whose URL its admin site, left blank, is derived.
  const named = { id: "old", name: "relay" };
  assert.equal(providers.mode(named), "config");
  assert.deepEqual(
    providers.fields(named).map(({ key, label }) => [key, label]),
    [["name", "settings.sub2api.provider_id"], ["adminBaseURL", "settings.sub2api.admin_base_url"],
      ["username", "settings.sub2api.username"], ["password", "settings.sub2api.password"]],
  );
  assert.equal(providers.fields(named)[1].placeholder, "settings.sub2api.codex_admin_base_url_placeholder");
  assert.deepEqual(providers.form.secrets, ["password"]);
  assert.equal(providers.providers.get(id).name, "");
  assert.equal("providerID" in providers.providers.get(id), false);
  assert.equal(providers.key({ id: "p", name: "my" }), "p");
  assert.equal(providers.name({ id: "p", name: "my" }), "my");
});

test("Claude providers keep the selected source across saving and reopening the form", async () => {
  const { Providers } = require("../ui/controllers.js");
  const providers = new Providers(async (command, { pool, value }) => {
    assert.equal(command, "save_provider");
    assert.equal(pool, "claude");
    assert.equal(value.mode, "address");
    assert.equal(value.baseURL, "https://relay.example");
    assert.equal(value.apiKeyVariable, "RELAY_KEY");
    return value;
  }, "claude");
  const id = providers.add();
  const draft = providers.providers.get(id);
  assert.equal(draft.mode, "address");
  assert.deepEqual(providers.form.sourceFields.address.map(([key]) => key),
    ["name", "baseURL", "apiKeyVariable"]);
  Object.assign(draft, { name: "Relay", baseURL: "https://relay.example", apiKeyVariable: "RELAY_KEY" });
  await providers.save(id);
  assert.equal(providers.providers.get(id).mode, "address");

  const legacy = { id: "old", name: "Team", baseURL: "https://team.example", settings: "Team" };
  providers.accept([legacy]);
  assert.equal(providers.providers.get("old").mode, undefined);
  assert.equal(providers.providers.get("old").settings, "Team");
  assert.deepEqual(providers.form.sourceFields.settings.map(([key]) => key), ["settings"]);
  // Configured by a settings file, its admin site is derived from the file's address.
  assert.deepEqual(providers.modes(), ["address", "settings"]);
  assert.equal(providers.mode(legacy), "settings");
  assert.equal(providers.fields(legacy).find((f) => f.key === "adminBaseURL").placeholder,
    "settings.sub2api.claude_settings_admin_base_url_placeholder");
});
