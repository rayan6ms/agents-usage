"use strict";

const CACHE_NAME = "agents-usage-mobile-v19";
const ROOT = new URL("./", self.location.href);
const SHELL_PATHS = new Set(
  ["", "app.css", "app.js", "manifest.webmanifest", "icon.svg", "warning-icon.svg", "icon-192.png", "icon-512.png"]
    .map(path => new URL(path, ROOT).pathname)
);
const SHELL = ["", "app.css", "app.js", "manifest.webmanifest", "icon.svg", "warning-icon.svg", "icon-192.png", "icon-512.png"]
  .map(path => new URL(path, ROOT).toString());

self.addEventListener("install", event => {
  event.waitUntil(caches.open(CACHE_NAME).then(cache => cache.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener("activate", event => {
  event.waitUntil(caches.keys().then(keys => Promise.all(keys.filter(key => key !== CACHE_NAME).map(key => caches.delete(key)))).then(() => self.clients.claim()));
});

self.addEventListener("fetch", event => {
  if (event.request.method !== "GET") return;
  const url = new URL(event.request.url);
  if (url.origin !== ROOT.origin || url.pathname.includes("/api/") || url.pathname.endsWith("/pair")) return;
  const cacheable = SHELL_PATHS.has(url.pathname) || url.pathname.includes("/provider-icons/");
  if (!cacheable) return;
  event.respondWith(fetch(event.request).then(response => {
    if (response.ok && response.type === "basic") {
      const clone = response.clone();
      event.waitUntil(caches.open(CACHE_NAME).then(cache => cache.put(event.request, clone)));
    }
    return response;
  }).catch(() => caches.match(event.request).then(cached => cached || new Response("Offline", { status: 503 }))));
});
