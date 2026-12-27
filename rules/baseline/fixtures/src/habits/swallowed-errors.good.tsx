export async function run() {
  try { first(); } catch (error) { throw new SaveError(error); }
  try { first(); } catch (error) { logger.error(error); throw error; }
  try { first(); } catch (error) { logger.error(error); return { failed: true }; }
  try { first(); } catch { setFailed(true); }
  try { first(); } finally { third(); }
  await save().catch((error) => { logger.error(error); process.exitCode = 1; });
  await save().catch(() => ({ failed: true }));
  await save().catch(showFailure);
  const schema = z.string().catch("unknown");
  const words = "catch {} and .catch(() => {})"; // catch {} .catch(() => {})
  items.forEach(() => {});
  return [schema, words];
}
