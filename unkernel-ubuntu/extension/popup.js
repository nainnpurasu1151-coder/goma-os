const input = document.getElementById("url");
chrome.storage.local.get("gomaUrl").then(({ gomaUrl }) => { if (gomaUrl) input.value = gomaUrl; });
document.getElementById("go").addEventListener("click", async () => {
  const url = input.value.trim();
  if (!url) { input.focus(); return; }
  await chrome.storage.local.set({ gomaUrl: url });
  const win = await chrome.windows.getCurrent();
  const tabs = await chrome.tabs.query({ windowId: win.id });
  const goma = tabs.find((t) => t.url && t.url.startsWith(url));
  const keep = goma || await chrome.tabs.create({ url, windowId: win.id });
  await chrome.tabs.update(keep.id, { active: true });
  const others = tabs.filter((t) => t.id !== keep.id).map((t) => t.id);
  if (others.length) await chrome.tabs.remove(others);
  window.close();
});
