items.forEach((item) => { show(item); });
await Promise.all(items.map(async (item) => { await store(item); }));
// items.forEach(async (item) => {});
