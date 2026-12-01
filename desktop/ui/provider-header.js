/* Provider branding in settings: the provider before its name, and the
   upstream application's optional mark immediately after it. */
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.CopoolProviderHeader = api;
})(globalThis, function () {
  const logos = {
    sub2api: "Sub2api",
    cliproxyapi: "CLIProxyAPI",
  };

  function create({ el }) {
    function icon(kind) {
      const logo = Object.hasOwn(logos, kind) ? logos[kind] : null;
      if (!logo) return null;
      const image = el("span", `provider-logo provider-logo-${kind}`);
      image.setAttribute("role", "img");
      image.setAttribute("aria-label", logo);
      image.title = logo;
      return image;
    }
    function contents({ kind = "sub2api", title, brand }) {
      const nodes = [];
      const image = icon(kind);
      if (image) nodes.push(image);
      const label = el("span", "provider-title", title);
      label.title = title;
      nodes.push(label);
      if (brand) nodes.push(brand);
      return nodes;
    }
    return { contents, icon };
  }

  return { create };
});
