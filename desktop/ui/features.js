"use strict";
let configurationCache = null;
/// Each pool proxy's configurationRead() as configurationCache was asked
/// for, by pool.
let configurationReads = {};
let installedEditors = [];
/// The third-party agents a switch can sync to, as the core located them.
let syncAgents = [];
const settingsController = new window.CopoolControllers.Settings(invoke);
/// The CLIProxyAPI providers, every pool's, and their forms.
const cliProxyApiProviders = new window.CopoolControllers.CliProxyApiProviders(invoke);
/// Each pool's providers and their Sub2api ones' forms.
const providerControllers = Object.fromEntries(
  PROVIDER_POOLS.map((target) => [
    target,
    new window.CopoolControllers.Providers(invoke, target),
  ]),
);
/// One controller per account pool; only the shown pool renders.
function poolController(target, onMutation) {
  const controller = new window.CopoolControllers.Accounts(
    poolInvoke(target),
    null,
    () => {
      if (controller !== accountsController) return;
      accountsCache = accountsController.accounts;
      renderAccounts(accountsCache);
      renderPendingWorkspaces();
      syncButtons();
    },
    onMutation,
    { pool: target },
  );
  return controller;
}
/// A pool's changed accounts go to its remote servers.
const poolControllers = Object.fromEntries(
  ACCOUNT_POOLS.map((target) => [
    target,
    poolController(target, () =>
      // Grok has no proxy, so no remote servers.
      PROXY_POOLS.includes(target)
        ? invoke("sync_remote_accounts", { pool: target }).catch((error) =>
          notice(error, true),
        )
        : undefined,
    ),
  ]),
);
let accountsController = poolControllers[pool];
/// Each pool's API proxy page; only the shown one renders, and shows each of
/// its notices once, however often the pools are switched.
const proxyControllers = Object.fromEntries(
  PROXY_POOLS.map((target) => {
    let shownNotice;
    const controller = new window.CopoolControllers.Proxy(
      poolInvoke(target),
      () => {
        if (controller !== proxyController) return;
        proxyCache = proxyController.proxyStatus;
        renderProxy();
        renderRemoteStates();
        syncButtons();
        if (proxyController.notice && proxyController.notice !== shownNotice) {
          shownNotice = proxyController.notice;
          const n = shownNotice;
          notice(n.message || tr(n.key, ...(n.args || [])), n.style === "error");
        }
      },
      { pool: target },
    );
    return [target, controller];
  }),
);
let proxyController = proxyControllers[proxyPool];
/// A field of a provider's form, Sub2api's or CLIProxyAPI's, as its
/// controller describes it (`formField` in controllers.js).
function providerField(form, provider, field, saved) {
  const row = el("label", "row provider-field");
  row.append(el("span", "", tr(field.label)));
  const input = el("input");
  input.type = field.type;
  input.required = field.required;
  input.value = provider[field.key] || "";
  input.autocomplete = field.type === "password" ? "new-password" : "off";
  input.setAttribute("aria-label", tr(field.label));
  input.oninput = () => (provider[field.key] = input.value);
  // Only a saved provider has a password to keep, as in the SwiftUI form.
  if (field.type === "password" && saved) input.placeholder = tr(field.keep);
  else input.placeholder = field.placeholder ? tr(field.placeholder) : "";
  row.append(input);
  form.append(row);
  return input;
}
/// A provider form's fields, in its body or the group each names; returns
/// their inputs by key.
function providerFields(body, provider, fields, saved) {
  const credentials = el("div", "provider-credentials");
  const inputs = {};
  for (const field of fields)
    inputs[field.key] = providerField(field.group === "credentials" ? credentials : body, provider, field, saved);
  if (credentials.childElementCount) body.append(credentials);
  return inputs;
}
/// The Claude settings file a provider names, typed or chosen with a
/// button inside its field.
function settingsFileButton(field, provider, rerender) {
  const choose = button("", "folder", "icon-btn", async () => {
    try {
      const path = await invoke("pick_settings_file");
      if (path) {
        provider.settings = path;
        rerender();
      }
    } catch (error) {
      notice(error, true);
    }
  });
  choose.type = "button";
  choose.title = tr("settings.sub2api.choose_settings_file");
  choose.setAttribute("aria-label", choose.title);
  field.classList.add("with-button");
  field.append(choose);
}
/// How a provider of a pool configured more than one way is configured, as
/// its controller names the ways (`modes`); returns the way chosen.
function providerMode(body, providers, provider, rerender) {
  const row = el("label", "row provider-field");
  row.append(el("span", "", tr("settings.sub2api.mode")));
  const select = el("select", "select");
  for (const mode of providers.modes()) {
    const option = el("option", "", tr(`settings.sub2api.mode_${mode}`));
    option.value = mode;
    select.append(option);
  }
  select.value = providers.mode(provider);
  select.onchange = () => {
    provider.mode = select.value;
    rerender();
  };
  row.append(select);
  body.append(row);
  return select.value;
}
/// The provider forms shown open, as `<pool>:<id>`, `cliproxyapi:<id>` for a
/// CLIProxyAPI provider's single form.
const expandedProviders = new Set();
const providerHeader = window.CopoolProviderHeader.create({ el });
/// A provider's form: its header, which opens and closes it, and removes
/// it; its fields (`fill`) when open; and its TLS switch and save.
function providerForm({ key, kind, title, brand, saved, provider, remove, removed, fill, save, savedNotice, rerender }) {
  const form = el("form", "provider-form");
  const header = el("div", "row provider-header");
  const toggle = button("", null, "provider-toggle", () => {
    if (expandedProviders.has(key)) expandedProviders.delete(key);
    else expandedProviders.add(key);
    rerender();
  });
  toggle.type = "button";
  toggle.setAttribute("aria-expanded", String(expandedProviders.has(key)));
  const chevron = icon("chevron-down");
  chevron.classList.add("provider-chevron");
  if (!expandedProviders.has(key)) chevron.classList.add("collapsed");
  toggle.append(chevron, ...providerHeader.contents({ kind, title, brand }));
  const trash = button("", "trash", "icon-btn", () =>
    action(
      async () => {
        await remove();
        expandedProviders.delete(key);
        rerender();
      },
      saved ? tr(removed) : undefined,
    ),
  );
  trash.type = "button";
  trash.title = tr("settings.sub2api.remove_provider");
  trash.setAttribute("aria-label", trash.title);
  header.append(toggle, trash);
  form.append(header);
  if (expandedProviders.has(key)) {
    const body = el("div", "provider-body");
    fill(body);
    const row = el("label", "row");
    row.append(el("span", "row-label", tr("settings.sub2api.allow_insecure_tls")));
    const check = el("input", "switch");
    check.type = "checkbox";
    check.checked = !!provider.allowInsecureTLS;
    check.onchange = () => (provider.allowInsecureTLS = check.checked);
    row.append(check);
    const actions = el("div", "provider-save");
    const submit = button(tr("common.save"), null, "btn primary");
    submit.type = "submit";
    actions.append(row, submit);
    body.append(actions);
    form.append(body);
  }
  // Enter confirms the field it is typed in, as leaving it does; only the
  // button saves.
  form.onkeydown = (event) => {
    const field = event.target;
    if (event.key !== "Enter" || event.isComposing || field.tagName !== "INPUT" || field.type === "checkbox") return;
    event.preventDefault();
    field.dispatchEvent(new Event("change"));
  };
  form.onsubmit = (event) => {
    event.preventDefault();
    action(async () => {
      // What a failed save left saved shows as well.
      try {
        await save();
      } finally {
        rerender();
      }
    }, tr(savedNotice));
  };
  return form;
}
/// Every pool's Sub2api provider forms and the CLIProxyAPI ones, or one
/// pool's.
function renderProviders(target = null) {
  if (target === null) {
    for (const each of PROVIDER_POOLS) renderProviders(each);
    renderCliProxyApiProviders();
    return;
  }
  const providers = providerControllers[target];
  const root = $(`${target === "codex" ? "" : `${target}-`}provider-forms`);
  const rerender = () => renderProviders(target);
  root.replaceChildren(
    ...providers.forms().map(([id, provider]) => {
      const saved = providers.isSaved(id);
      return providerForm({
        key: `${target}:${id}`,
        kind: provider.kind,
        title: providers.name(provider) || P.providerTitle(provider.kind),
        brand: brandIcon(target),
        saved,
        provider,
        remove: () => providers.remove(id),
        removed: providers.savedNotice(),
        save: () => providers.save(id),
        savedNotice: providers.savedNotice(),
        rerender,
        fill(body) {
          const mode = providers.modes().length ? providerMode(body, providers, provider, rerender) : null;
          const inputs = providerFields(body, provider, providers.fields(provider, mode), saved);
          if (inputs.settings) settingsFileButton(inputs.settings.parentElement, provider, rerender);
        },
      });
    }),
  );
}
/// The CLIProxyAPI providers' forms, one each for every pool.
function renderCliProxyApiProviders() {
  const root = $("cliproxyapi-provider-forms");
  const rerender = renderCliProxyApiProviders;
  root.replaceChildren(
    ...[...cliProxyApiProviders.providers].map(([id, provider]) => {
      const saved = cliProxyApiProviders.isSaved(id);
      return providerForm({
        key: `cliproxyapi:${id}`,
        kind: "cliproxyapi",
        title: provider.name || P.providerTitle("cliproxyapi"),
        brand: null,
        saved,
        provider,
        remove: async () => {
          await cliProxyApiProviders.remove(id);
          if (saved) await providersChanged();
        },
        removed: "settings.notice.cliproxyapi_saved",
        save: async () => {
          await cliProxyApiProviders.save(id);
          await providersChanged();
        },
        savedNotice: "settings.notice.cliproxyapi_saved",
        rerender,
        fill(body) {
          providerFields(body, provider, cliProxyApiProviders.fields(), saved);
          body.append(el("p", "provider-hint", tr("settings.cliproxyapi.codex_hint")));
        },
      });
    }),
  );
}
/// Every pool's providers read again after a CLIProxyAPI provider, which
/// they share, is saved or removed: their import menus list it.
async function providersChanged() {
  await Promise.all(PROVIDER_POOLS.map((pool) => providerControllers[pool].load()));
}
/// Imports the accounts of one provider, restoring removed cards.
async function syncProvider(target, key) {
  const controller = poolControllers[target];
  if (controller.importing) return;
  controller.importing = true;
  syncButtons();
  try {
    await droppingNewCards($("import-open"), () => action(async () => {
      const count = await invoke("refresh_provider", { pool: target, id: key, sync: true });
      // The cards' providers, as the sync left them.
      await providerControllers[target].load();
      const kind = providerControllers[target].find(key)?.kind;
      const [synced, argument, tone] = P.providerSyncNotice(kind, count, tr(`pool.${target}`));
      notice(tr(synced, argument), tone);
    }));
  } finally {
    controller.importing = false;
    syncButtons();
  }
}
async function initializeFeatures() {
  // Locating OpenCode's storage asks its executable for its version, which
  // must not hold up the rest of the settings.
  invoke("sync_agents")
    .then((agents) => {
      syncAgents = agents;
      renderAgentSync();
    })
    .catch((error) => notice(error, true));
  [configurationCache, installedEditors] = await Promise.all([
    invoke("configuration"),
    invoke("installed_editors"),
  ]);
  // A pool's provider store that cannot be read must not keep the rest of
  // the app from rendering.
  await Promise.all([
    ...PROVIDER_POOLS.map((target) =>
      providerControllers[target].load().catch((error) => notice(error, true)),
    ),
    cliProxyApiProviders.load().catch((error) => notice(error, true)),
  ]);
  renderProviders();
  const none = el("option", "", tr("common.none"));
  none.value = "";
  $("restart-target").replaceChildren(
    none,
    ...installedEditors.map((editor) => {
      const option = el("option", "", editor.label);
      option.value = editor.id;
      return option;
    }),
  );
  $("restart-target").value = preferences.restartEditorTargets[0] || "";
  $("restart-target").onchange = () =>
    savePreference({
      restartEditorTargets: $("restart-target").value
        ? [$("restart-target").value]
        : [],
    });
}
/// The pool's colored icon from the header, for provider rows and menus.
/// Each copy keeps its own gradient: one inside the header, which is hidden
/// on subpages, would not paint.
let brandIcons = 0;
function brandIcon(target) {
  const icon = document
    .querySelector(`.pool-btn[data-pool="${target}"] svg`)
    .cloneNode(true);
  for (const gradient of icon.querySelectorAll("[id]")) {
    const id = `${gradient.id}-${++brandIcons}`;
    for (const node of icon.querySelectorAll(`[fill="url(#${gradient.id})"]`))
      node.setAttribute("fill", `url(#${id})`);
    gradient.id = id;
  }
  icon.classList.add("provider-brand");
  return icon;
}
/// The third-party agents shown expanded; all start collapsed.
const expandedAgents = new Set();
/// Each third-party agent's row: its switch, shown at once, and once the
/// core has located the agents, the file it writes and a chip per pool.
function renderAgentSync() {
  for (const root of document.querySelectorAll(".agent-sync[data-agent]")) {
    const id = root.dataset.agent;
    const input = root.querySelector(".agent-sync-head .switch");
    input.checked = P.agentSync(preferences, id).enabled;
    input.onchange = () =>
      savePreference((current) => P.setAgentSync(current, id, input.checked));
  }
  for (const row of P.agentSyncRows(preferences, syncAgents)) {
    const root = document.querySelector(`.agent-sync[data-agent="${row.id}"]`);
    if (!root) continue;
    const expanded = expandedAgents.has(row.id);
    const toggle = root.querySelector(".agent-sync-toggle");
    toggle.setAttribute("aria-expanded", String(expanded));
    toggle.onclick = () => {
      if (expandedAgents.has(row.id)) expandedAgents.delete(row.id);
      else expandedAgents.add(row.id);
      renderAgentSync();
    };
    root.querySelector(".agent-sync-body").hidden = !expanded;
    const target = root.querySelector(".agent-sync-target");
    target.textContent = row.target || tr("settings.agent_sync.not_found");
    target.title = row.target || "";
    target.classList.toggle("missing", !row.found);
    const pools = root.querySelector(".agent-sync-pools");
    // Rebuilt only when the agent's pools change, so a chip keeps focus.
    const signature = row.pools.map(({ pool }) => pool).join(" ");
    if (pools.dataset.pools !== signature) {
      pools.dataset.pools = signature;
      pools.replaceChildren(
        ...row.pools.map(({ pool: target }) => {
          const chip = el("button", "agent-sync-pool");
          chip.type = "button";
          chip.dataset.pool = target;
          chip.append(brandIcon(target), el("span"));
          chip.onclick = () =>
            savePreference((current) => P.toggleAgentSyncPool(current, row.id, target));
          return chip;
        }),
      );
    }
    for (const { pool: target, chosen } of row.pools) {
      const chip = pools.querySelector(`[data-pool="${target}"]`);
      chip.setAttribute("aria-pressed", String(chosen));
      chip.disabled = !row.enabled;
      chip.querySelector("span").textContent = tr(`pool.${target}`);
    }
  }
}
/// Choose the provider first, then the pool whose form to open.
$("provider-add").onclick = ({ currentTarget: trigger }) => {
  if (menus.isOpenFor(trigger)) {
    closeMenu(true);
    return;
  }
  showMenu(trigger, P.providerAddMenu(tr, brandIcon, addProvider, providerHeader.icon));
};
/// A new provider's form opens, ready to fill in: a Sub2api one in its
/// pool, a CLIProxyAPI one, which every pool shares, in none.
function addProvider(target, kind) {
  if (kind === "cliproxyapi") {
    expandedProviders.add(`cliproxyapi:${cliProxyApiProviders.add()}`);
    renderCliProxyApiProviders();
    return;
  }
  expandedProviders.add(`${target}:${providerControllers[target].add()}`);
  renderProviders(target);
}
/// Adds an account, signs one in again, or authorizes a pending workspace,
/// waiting for the browser sign-in in a dialog that can cancel it.
function signIn(workspace = null, kind = "add", pending = null) {
  // A pending workspace's account comes out of the pending list.
  const origin = pending ? $("pending-workspaces") : $("add-account");
  return droppingNewCards(origin, () => signInOnce(workspace, kind, pending));
}
async function signInOnce(workspace, kind, pending) {
  try {
    const labels = await accountsController.login(
      workspace,
      () => $("login-dialog").showModal(),
      pending?.id,
    );
    if (labels === false) return;
    notice(
      pending
        ? tr("accounts.notice.workspace_authorized_format", pending.workspaceName)
        : tr(
            kind === "reauthenticate"
              ? "accounts.notice.imported_format"
              : "accounts.notice.imported_new_format",
            labels.join(", "),
          ),
    );
  } catch (error) {
    notice(error, true);
  } finally {
    $("login-dialog").close();
    await refreshView().catch((error) => notice(error, true));
  }
}
$("login-cancel").onclick = () => cancelSignIn();
$("login-dialog").addEventListener("cancel", () => cancelSignIn());
function cancelSignIn() {
  accountsController.cancelLogin().catch(() => {});
  notice(tr("error.oauth.request_cancelled"), true);
}
$("add-account").onclick = () =>
  accountsController.adding ? cancelSignIn() : signIn();
/// Imports through Swift's isImporting state; a cancelled picker is silent.
function importAccounts(task, key) {
  return droppingNewCards($("import-open"), () => importAccountsOnce(task, key));
}
async function importAccountsOnce(task, key) {
  try {
    const labels = await task();
    if (labels?.length) notice(tr(key, labels.join(", ")));
  } catch (error) {
    notice(error, true);
  } finally {
    await refreshView().catch((error) => notice(error, true));
  }
}
function importAccountFile() {
  importAccounts(
    () => accountsController.importFile(),
    "accounts.notice.imported_new_format",
  );
}
const remoteDrafts = new Map();
function remoteField(
  form,
  server,
  key,
  label,
  type = "text",
  onEdit = null,
  disabled = false,
) {
  const row = el("label", "row provider-field");
  row.append(el("span", "", tr(label)));
  const input = el("input");
  input.type = type;
  input.value = server[key] ?? "";
  input.setAttribute("aria-label", tr(label));
  if (type === "number") {
    input.min = "1";
    input.max = "65535";
  }
  input.disabled = disabled;
  input.oninput = () => {
    server[key] = type === "number" ? Number(input.value) : input.value;
    onEdit?.();
  };
  row.append(input);
  form.append(row);
}
const expandedRemotes = new Set();
const remoteTitles = {
  save: "common.save",
  removeLocal: "proxy.remote.action.remove_local",
  discover: "proxy.remote.action.discover",
  deploy: "common.deploy",
  syncAccounts: "proxy.remote.action.sync_accounts",
  refresh: "common.refresh",
  start: "common.start",
  stop: "common.stop",
  logs: "common.logs",
  uninstall: "proxy.remote.action.uninstall_remote",
};
const remoteOperations = { syncAccounts: "sync", refresh: "status" };
/// The card's actions by what they act on: the saved card, the running
/// service, the deployment, and the destructive removals kept apart.
const remoteActionGroups = {
  save: ["save"],
  runtime: ["start", "stop", "refresh", "logs"],
  deploy: ["discover", "deploy", "syncAccounts"],
  danger: ["removeLocal", "uninstall"],
};
const remoteActionIcons = {
  removeLocal: "trash",
  discover: "search",
  deploy: "upload",
  syncAccounts: "sync",
  refresh: "refresh",
  start: "play",
  stop: "stop",
  logs: "logs",
  uninstall: "uninstall",
};
/// The shown pool's remote servers.
function shownRemotes() {
  return [...remoteDrafts].filter(
    ([, server]) => (server.pool || "codex") === proxyPool,
  );
}
function renderRemotes() {
  $("remote-list").replaceChildren();
  for (const [id, server] of shownRemotes()) {
    const form = el("form", "remote-form");
    form.dataset.serverId = id;
    const header = button("", null, "remote-card-header", () => {
      if (expandedRemotes.has(id)) expandedRemotes.delete(id);
      else expandedRemotes.add(id);
      renderRemotes();
    });
    header.type = "button";
    const heading = P.remoteHeader({
      ...server,
      expanded: expandedRemotes.has(id),
    });
    const text = el("div", "remote-heading");
    text.append(el("h3", "", heading.title));
    if (heading.subtitle) text.append(el("span", "", heading.subtitle));
    // The status pill, collapsed or not, as RemoteServerCardPrimitives.
    const pill = el("span", "state remote-state");
    pill.append(el("span", "dot"), el("span"));
    header.append(
      icon("server"),
      text,
      pill,
      icon(expandedRemotes.has(id) ? "chevron-up" : "chevron-down"),
    );
    form.append(header);
    if (expandedRemotes.has(id)) {
      const grid = el("div", "remote-fields");
      for (const [key, label, type] of [
        ["label", "name"],
        ["host", "host"],
        ["sshPort", "ssh_port", "number"],
        ["sshUser", "ssh_user"],
        ["remoteDir", "deploy_dir"],
        ["listenPort", "proxy_port", "number"],
      ])
        remoteField(grid, server, key, `proxy.remote.field.${label}`, type);
      form.append(grid);
      const auth = el("label", "row remote-auth");
      auth.append(el("span", "row-label", tr("proxy.remote.auth.title")));
      const select = el("select", "select");
      for (const [value, label] of [
        ["keyPath", "path"],
        ["keyContent", "private_key"],
        ["password", "password"],
      ]) {
        const option = el("option", "", tr(`proxy.remote.auth.${label}`));
        option.value = value;
        select.append(option);
      }
      select.value = server.authMode;
      select.onchange = () => {
        server.authMode = select.value;
        renderRemotes();
      };
      auth.append(select);
      form.append(auth);
      if (server.authMode === "keyContent") {
        const area = el("textarea", "remote-private-key");
        area.value = server.privateKey || "";
        area.setAttribute("aria-label", tr("proxy.remote.auth.private_key"));
        area.oninput = () => (server.privateKey = area.value);
        form.append(area);
      } else {
        const row = el("div", "remote-identity");
        remoteField(
          row,
          server,
          server.authMode === "password" ? "password" : "identityFile",
          `proxy.remote.auth.${server.authMode === "password" ? "password" : "path"}`,
          server.authMode === "password" ? "password" : "text",
        );
        if (server.authMode !== "password") {
          const choose = button("", "folder", "icon-btn", async () => {
            try {
              const path = await proxyController.chooseIdentityFile();
              if (path) {
                server.identityFile = path;
                renderRemotes();
              }
            } catch (error) {
              notice(error, true);
            }
          });
          choose.type = "button";
          choose.title = tr("proxy.remote.auth.choose_key_file");
          choose.setAttribute("aria-label", choose.title);
          row.append(choose);
        }
        form.append(row);
      }
      const service = el("div", "remote-service");
      service.append(
        el("div", "remote-status"),
        el("div", "remote-actions action-bar"),
        el("div", "remote-actions action-bar"),
        el("div", "remote-feedback"),
      );
      const [runtime, deploy] = service.querySelectorAll(".remote-actions");
      runtime.dataset.group = "runtime";
      deploy.dataset.group = "deploy";
      const save = el("div", "remote-actions save-actions");
      save.dataset.group = "save";
      const danger = el("div", "remote-actions danger-actions");
      danger.dataset.group = "danger";
      const guide = el("details", "remote-action-guide");
      guide.append(
        el("summary", "", tr("proxy.remote.help.title")),
      );
      for (const help of P.remoteHelp(proxyController.remoteButtons(id))) {
        const line = el("p");
        line.append(
          el("b", "", tr(remoteTitles[help.action])),
          el("span", "", tr(help.key)),
        );
        guide.append(line);
      }
      form.append(save, service, el("div", "remote-output"), guide, danger);
    }
    form.onsubmit = (event) => {
      event.preventDefault();
      saveRemoteDraft(id);
    };
    $("remote-list").append(form);
  }
  renderRemoteStates();
}
async function saveRemoteDraft(id) {
  const saved = await proxyController.saveRemoteCard(remoteDrafts.get(id));
  if (!saved) return;
  remoteDrafts.set(id, saved);
  renderRemotes();
}
function renderRemoteStates() {
  for (const form of document.querySelectorAll(
    ".remote-form[data-server-id]",
  )) {
    const id = form.dataset.serverId,
      server = remoteDrafts.get(id),
      actions = form.querySelectorAll(".remote-actions[data-group]");
    const status = proxyController.remoteStatuses[id];
    const pill = form.querySelector(".remote-state");
    pill.classList.toggle("running", !!status?.running);
    // RemoteServerConfiguration.statusLabel, "Unknown" included.
    pill.lastChild.textContent = !status
      ? "Unknown"
      : tr(status.running ? "proxy.status.running" : "proxy.status.stopped");
    if (!actions.length) continue;
    const descriptors = proxyController.remoteButtons(id);
    const key = JSON.stringify(descriptors);
    if (form.dataset.actionsKey !== key) {
      form.dataset.actionsKey = key;
      for (const group of actions) {
        group.replaceChildren();
        for (const descriptor of remoteActionGroups[group.dataset.group]
          .map((intent) => descriptors.find((d) => d.intent === intent))
          .filter(Boolean)) {
          const control = button(
            tr(remoteTitles[descriptor.intent]),
            descriptor.showsProgress
              ? "refresh"
              : remoteActionIcons[descriptor.intent] || null,
            descriptor.intent === "save"
              ? "btn primary"
              : group.dataset.group === "danger"
                ? "btn plain destructive"
                : `btn quiet${descriptor.intent === "stop" ? " destructive" : ""}`,
            async () => {
              if (descriptor.intent === "save") {
                await saveRemoteDraft(id);
                return;
              }
              if (descriptor.intent === "removeLocal") {
                if (await proxyController.removeRemote(id)) {
                  remoteDrafts.delete(id);
                  expandedRemotes.delete(id);
                  renderRemotes();
                }
                return;
              }
              await proxyController.remoteAction(
                id,
                remoteOperations[descriptor.intent] || descriptor.intent,
                server.label,
                descriptor.intent,
              );
            },
          );
          control.type = "button";
          control.disabled = !descriptor.enabled;
          control.dataset.available = String(descriptor.enabled);
          if (descriptor.showsProgress) control.classList.add("spinning");
          control.title = tr(P.remoteHelp([descriptor])[0].key);
          group.append(control);
        }
      }
    }
    const feedback = form.querySelector(".remote-feedback");
    feedback.replaceChildren();
    const f = proxyController.feedbacks[id];
    if (f) {
      feedback.className = `remote-feedback message ${f.state === "failure" ? "bad" : "good"}`;
      feedback.append(
        el("span", "message-dot"),
        el("span", "message-body", f.message || tr(f.key, ...(f.args || []))),
      );
      const close = button("", "close", "icon-btn", () =>
        proxyController.dismissFeedback(id),
      );
      close.type = "button";
      close.setAttribute("aria-label", tr("common.close"));
      feedback.append(close);
    } else feedback.className = "remote-feedback";
    const output = form.querySelector(".remote-output");
    const outputKey = JSON.stringify([
      proxyController.remoteStatuses[id],
      proxyController.remoteLogs[id],
      proxyController.remoteDiscoveries[id],
    ]);
    if (output.dataset.renderKey === outputKey) continue;
    output.dataset.renderKey = outputKey;
    output.replaceChildren();
    const statusSlot = form.querySelector(".remote-status");
    statusSlot.replaceChildren();
    const details = el("div", "value-grid remote-details");
    P.remoteDetails(status).forEach((detail, index) => {
      const label = [
        tr("proxy.detail.base_url"),
        tr("proxy.detail.api_key"),
        extra("Service", "服务"),
      ][index];
      const secret = index === 1 && detail.canCopy;
      const cell = el("span", "value-cell");
      const value = el(
        "span",
        `value${index === 2 ? "" : " mono"}${secret ? " secret" : ""}`,
      );
      showValue(value, detail.canCopy ? detail.value : "", detail.value, secret);
      cell.append(value);
      if (secret) {
        const reveal = button("", "eye", "icon-btn", () => {
          const shown = reveal.getAttribute("aria-pressed") !== "true";
          reveal.setAttribute("aria-pressed", String(shown));
          showValue(value, detail.value, detail.value, !shown);
        });
        reveal.type = "button";
        reveal.setAttribute("aria-pressed", "false");
        reveal.setAttribute("aria-label", "Show API key");
        cell.append(reveal);
      }
      if (detail.canCopy) cell.append(copyButton(detail.value));
      details.append(el("span", "value-label", label), cell);
    });
    output.append(details);
    if (status) {
      const metrics = el("div", "remote-metrics");
      for (const metric of P.remoteMetrics(status)) {
        const card = el("div", "remote-metric");
        card.append(
          el(
            "span",
            "",
            {
              installed: "Installed",
              serviceInstalled: "Systemd",
              enabled: "Enabled",
              running: "Running",
              pid: "PID",
            }[metric.id],
          ),
          el("span", "", metric.value),
        );
        metrics.append(card);
      }
      statusSlot.append(metrics);
      if (status.lastError)
        output.append(el("p", "error", tr(status.lastError)));
    }
    // RemoteServerDiscoverySection and its cards.
    const discoveries = proxyController.remoteDiscoveries[id] || [];
    if (discoveries.length)
      output.append(
        el("div", "subhead", tr("proxy.remote.discovery.title")),
      );
    for (const found of discoveries) {
      const card = el("div", "remote-discovery");
      const flag = (key) => found[key] === "1";
      const label = found.label?.trim() || found.service_name;
      const summary = el("div", "remote-discovery-summary");
      summary.append(el("span", "row-name", label));
      if (label !== found.service_name)
        summary.append(el("span", "secondary mono", found.service_name));
      summary.append(
        el(
          "span",
          "secondary",
          [
            flag("running") ? "running" : "stopped",
            flag("enabled") ? "enabled" : "disabled",
            flag("installed") ? "binary_present" : "binary_missing",
          ]
            .map((state) => tr(`proxy.remote.discovery.state.${state}`))
            .join(" · "),
        ),
      );
      const values = el("dl", "kv");
      for (const [key, value] of [
        ["remote_dir", found.remote_dir],
        ["listen_port", found.listen_port],
        ["base_url", found.base_url],
        [
          "api_key",
          tr(
            flag("api_key_present")
              ? "proxy.remote.discovery.api_key_present"
              : "proxy.remote.discovery.api_key_missing",
          ),
        ],
      ])
        values.append(
          el("dt", "", tr(`proxy.remote.discovery.${key}`)),
          el("dd", "", value),
        );
      card.append(summary);
      const adopt = button(
        tr("proxy.remote.discovery.use_instance"),
        null,
        "btn quiet prominent",
        async () => {
          const next = {
            ...server,
            id: found.server_id || id,
            remoteDir: found.remote_dir,
            listenPort: Number(found.listen_port),
            label: found.label || server.label,
          };
          const saved = await proxyController.saveRemoteCard(next, id);
          if (!saved) return;
          remoteDrafts.delete(id);
          remoteDrafts.set(saved.id, saved);
          expandedRemotes.add(saved.id);
          renderRemotes();
          await proxyController.remoteAction(saved.id, "status", saved.label, "refresh");
        },
      );
      adopt.disabled = !!proxyController.activeActions[id];
      adopt.type = "button";
      card.append(adopt, values);
      output.append(card);
    }
    const logs = P.remoteLogs(proxyController.remoteLogs[id]);
    const logView = el("details", "remote-logs");
    logView.open = logs.canCopy;
    const summary = el("summary", "", tr("proxy.remote.logs"));
    if (logs.canCopy) summary.append(copyButton(logs.content));
    logView.append(summary, el("pre", "remote-log", logs.content));
    output.append(logView);
  }
}
function copyButton(value) {
  const copy = button("", "copy", "icon-btn", (event) => {
    event.preventDefault();
    navigator.clipboard
      .writeText(value)
      .then(() => notice(extra("Copied", "已复制")))
      .catch((error) => notice(error, true));
  });
  copy.type = "button";
  copy.title = tr("common.copy");
  copy.setAttribute("aria-label", copy.title);
  return copy;
}
// A new server's directory and port, apart for each pool, so that the
// pools' daemons can share a host; the ports are their local proxies'.
const REMOTE_DEFAULTS = {
  codex: { remoteDir: "/opt/codex-tools", listenPort: 8787 },
  claude: { remoteDir: "/opt/copool-claude", listenPort: 8788 },
  antigravity: { remoteDir: "/opt/copool-antigravity", listenPort: 8789 },
};
// Adding a server takes no lock, as Swift's addRemoteServer.
$("remote-add").onclick = () =>
  action(async () => {
    const id = crypto.randomUUID();
    const saved = await proxyController.saveRemote({
      id,
      label: "new-server",
      host: "",
      sshPort: 22,
      sshUser: "root",
      authMode: "keyPath",
      ...REMOTE_DEFAULTS[proxyPool],
    });
    remoteDrafts.set(id, saved);
    expandedRemotes.add(id);
    renderRemotes();
  });
let tunnelConfiguration = proxyController.tunnelConfiguration;
function renderTunnelControls() {
  const root = $("tunnel-controls");
  root.replaceChildren();
  const row = el("label", "row");
  row.append(el("span", "row-label", tr("proxy.section.public_access")));
  const mode = el("select", "select");
  const modes = P.publicModes(
    tunnelConfiguration.tunnelMode,
    !proxyController.tunnelStatus.running,
  );
  for (const choice of modes) {
    const option = el(
      "option",
      "",
      tr(`proxy.public.mode.${choice.mode}_kicker`),
    );
    option.value = choice.mode;
    option.selected = choice.selected;
    mode.append(option);
  }
  mode.disabled = !modes[0].isEnabled || !proxyController.canEditTunnel;
  mode.onchange = () => {
    tunnelConfiguration.tunnelMode = mode.value;
    saveTunnelConfiguration();
    renderTunnelControls();
  };
  row.append(mode);
  root.append(row);
  const http = el("label", "row");
  http.append(el("span", "row-label", "HTTP/2"));
  const toggle = el("input", "switch");
  toggle.type = "checkbox";
  toggle.checked = tunnelConfiguration.useHTTP2;
  toggle.disabled = !proxyController.canEditTunnel;
  toggle.onchange = () => {
    tunnelConfiguration.useHTTP2 = toggle.checked;
    saveTunnelConfiguration();
  };
  http.append(toggle);
  root.append(http);
  if (tunnelConfiguration.tunnelMode === "named")
    for (const [key, label, type] of [
      ["apiToken", "api_token", "password"],
      ["accountId", "account_id"],
      ["zoneId", "zone_id"],
      ["namedHostname", "hostname"],
    ])
      remoteField(
        root,
        tunnelConfiguration,
        key,
        `proxy.public.field.${label}`,
        type,
        // Edits enable Start; the hostname is saved as it is typed.
        () => {
          if (key === "namedHostname") scheduleTunnelSave();
          renderTunnelState();
        },
        !proxyController.canEditTunnel,
      );
  else
    root.append(
      el("p", "setting-description", tr("proxy.public.quick_note_message")),
    );
  const actions = el("div", "action-bar tunnel-actions");
  for (const [op, label, glyph] of [
    ["start", "start_action", "play"],
    ["stop", "stop_action", "stop"],
    ["status", "refresh_status", "refresh"],
  ]) {
    const control = button(
      tr(`proxy.public.${label}`),
      glyph,
      `btn quiet${op === "stop" ? " destructive" : ""}`,
      () => runTunnel(op),
    );
    control.dataset.tunnelAction = op;
    actions.append(control);
  }
  const statusList = el("dl", "kv");
  statusList.id = "tunnel-status";
  root.append(actions, statusList);
  renderTunnelState();
}
function renderTunnelState() {
  const status = proxyController.tunnelStatus;
  $("public-enabled").checked = tunnelConfiguration.enabled;
  const list = $("tunnel-status");
  if (list) {
    const labels = {
      status: "proxy.public.status_title",
      url: "proxy.public.url_title",
      "install-path": "proxy.public.install_path_title",
      "last-error": "proxy.detail.last_error",
    };
    list.replaceChildren();
    for (const card of P.publicStatus({
      ...status,
      publicURL: status.publicURL ?? status.publicUrl ?? undefined,
    })) {
      const value = el("dd", `truncate-${card.truncation}`);
      const text = tr(card.headline);
      value.append(el("span", "", text));
      value.title = text;
      if (card.copyValue) value.append(copyButton(card.copyValue));
      list.append(el("dt", "", tr(labels[card.id])), value);
    }
  }
  $("tunnel-install").closest(".value-card").hidden = status.installed;
  // Without cloudflared only the install card shows, as PublicAccessSection.
  $("tunnel-controls").hidden = !status.installed;
  // Open while the tunnel runs, as applyCloudflaredStatus.
  if (status.running) openDisclosure("public-details");
  const editable = proxyController.canEditTunnel;
  for (const control of $("tunnel-controls").querySelectorAll(
    "select, input",
  ))
    control.disabled =
      !editable ||
      (control.tagName === "SELECT" &&
        !P.publicModes(tunnelConfiguration.tunnelMode, !status.running)[0]
          .isEnabled);
  for (const node of document.querySelectorAll("[data-tunnel-action]")) {
    const intent = node.dataset.tunnelAction;
    const descriptor = proxyController.publicButtons.find(
      (b) => (b.intent === "refreshStatus" ? "status" : b.intent) === intent,
    );
    node.hidden = !descriptor;
    node.disabled = !descriptor?.enabled;
  }
}
async function runTunnel(operation) {
  await action(() => proxyController.tunnelAction(operation));
}
$("public-enabled").onchange = () => {
  tunnelConfiguration.enabled = $("public-enabled").checked;
  // Enabling opens the section, as setPublicAccessEnabled.
  if (tunnelConfiguration.enabled) openDisclosure("public-details");
  saveTunnelConfiguration();
};
$("tunnel-install").onclick = () => runTunnel("install");
const initializeBaseFeatures = initializeFeatures;
initializeFeatures = async () => {
  await initializeBaseFeatures();
  // Every pool's servers; each pool's page shows its own.
  for (const server of configurationCache.remoteServers) {
    remoteDrafts.set(server.id, server);
    // A placeholder draft opens, as RemoteServerCardView.isPlaceholderDraft.
    if (!server.label?.trim() || server.label.trim() === "new-server")
      expandedRemotes.add(server.id);
  }
  renderRemotes();
  for (const controller of Object.values(proxyControllers))
    controller.adoptTunnel(controller.localConfiguration(configurationCache).cloudflared);
  renderTunnelControls();
};
function renderPendingWorkspaces() {
  const root = $("pending-workspaces");
  root.replaceChildren();
  const presentation = accountsController.presentation(collapsed);
  const visible = presentation.pending;
  if (!presentation.showPending) return;
  const block = el("section", "block pending");
  const head = el("div", "block-head");
  head.append(el("span", "block-title", tr("accounts.pending.title")));
  block.append(head);
  if (presentation.pendingError)
    block.append(el("p", "error", presentation.pendingError));
  block.append(
    el("p", "setting-description", tr("accounts.pending.subtitle")),
  );
  for (const workspace of visible) {
    const authorizing = accountsController.authorizing === workspace.id;
    const row = el("div", "row pending-workspace");
    row.append(
      el(
        "span",
        "row-label row-name",
        workspace.workspaceName || workspace.workspaceId,
      ),
      // As the SwiftUI pending card: Authorize, or Cancel while authorizing.
      button(
        tr(authorizing ? "common.cancel" : "accounts.pending.action.authorize"),
        null,
        `btn quiet${authorizing ? "" : " prominent"}`,
        () =>
          authorizing
            ? cancelSignIn()
            : signIn(workspace.workspaceId, "authorize", workspace),
      ),
    );
    row.lastChild.disabled =
      !authorizing &&
      (accountsController.adding ||
        accountsController.importing ||
        accountsController.refreshing ||
        !!accountsController.authorizing);
    const remove = button("", "trash", "icon-btn destructive", () =>
      action(
        () => accountsController.dismissPending(workspace.id),
        null,
        false,
      ),
    );
    remove.title = tr("common.remove");
    remove.setAttribute("aria-label", remove.title);
    remove.disabled = authorizing;
    row.append(remove);
    block.append(row);
  }
  root.append(block);
}
/// The tunnel's save as the pool shown, waiting while its hostname is typed
/// (controllers.js's PendingSave): Swift's scheduleProxyConfigurationSync.
const tunnelSave = new window.CopoolControllers.PendingSave();
/// Saves the tunnel draft of the pool shown now, after one still waiting for
/// another pool.
function tunnelSaver(controller = proxyController) {
  return () => action(() => controller.updateTunnel(), null, false);
}
async function saveTunnelConfiguration() {
  await tunnelSave.now(proxyController, tunnelSaver());
}
function scheduleTunnelSave() {
  tunnelSave.schedule(proxyController, tunnelSaver());
}

let lastRefreshActivity = [];
function applyRefreshActivity(activity = lastRefreshActivity) {
  lastRefreshActivity = activity;
  // Activity covers every pool; each pool waits only on its own accounts,
  // explicit pool-wide refreshes (`pool:<pool>`), card renewals (`renew:<id>`),
  // and greetings (`hi:sent:<id>` / `hi:received:<id>`).
  const renewing = activity
    .filter((entry) => entry.startsWith("renew:"))
    .map((entry) => entry.slice("renew:".length));
  const hi = new Map();
  for (const entry of activity) {
    if (entry.startsWith("hi:received:")) {
      const id = entry.slice("hi:received:".length);
      if (!hi.has(id)) hi.set(id, "received");
    } else if (entry.startsWith("hi:sent:")) {
      hi.set(entry.slice("hi:sent:".length), "sent");
    }
  }
  for (const [target, controller] of Object.entries(poolControllers)) {
    const owns = (id) => controller.accounts.some((a) => a.id === id);
    controller.syncActivity(
      activity.filter(owns),
      activity.includes(`pool:${target}`),
      renewing.filter(owns),
      [...hi.entries()].filter(([id]) => owns(id)),
    );
  }
}
async function syncRefreshActivity() {
  applyRefreshActivity(await invoke("refresh_activity"));
}
async function refreshFeatureState() {
  const reads = Object.fromEntries(
    PROXY_POOLS.map((target) => [target, proxyControllers[target].configurationRead()]),
  );
  const [settings, provider, activity, ...tunnels] = await Promise.all([
    invoke("configuration"),
    invoke("current_provider"),
    invoke("refresh_activity"),
    ...PROXY_POOLS.map((target) =>
      proxyControllers[target].invoke("tunnel_action", { action: "status", value: null }),
    ),
  ]);
  applyRefreshActivity(activity);
  PROXY_POOLS.forEach((target, index) => {
    const controller = proxyControllers[target];
    controller.tunnelStatus = tunnels[index];
    controller.remoteServers = controller.ownServers(settings.remoteServers);
    controller.applyLocal(
      controller.proxyStatus,
      controller.localConfiguration(settings),
      tunnels[index],
      reads[target],
    );
  });
  configurationCache = settings;
  configurationReads = reads;
  settingsController.accept(provider.id);
}
window.__TAURI__.event
  .listen("remote-sync-error", ({ payload }) => notice(payload, true))
  .catch((error) => notice(error, true));
