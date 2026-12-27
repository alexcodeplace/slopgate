items.forEach(async (item) => { await store(item); });
items
  .filter(Boolean)
  .forEach(async function (item) { await store(item); });
