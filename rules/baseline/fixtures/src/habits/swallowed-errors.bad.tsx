export async function run() {
  try { first(); second(); } catch {}
  try { first(); } catch (error) { /* it never fails */ }
  try {
    first();
  } catch (error) {
    // nothing to do
  } finally {
    third();
  }
  await save().catch(() => {});
  await save()
    .then(first)
    .catch((error) => { /* later */ });
  await save().catch(function () {});
  await save().catch(() => undefined);
  await save().catch(noop);
  try { first(); } catch (error) { logger.error("failed", error); }
  try {
    first();
  } catch (error) {
    // tell the log twice
    this.logger.warn("failed");
    log.error(error);
  }
  await save().catch((error) => logger.error(error));
  await save().catch((error) => { log.warn(error); });
  await save().catch(logger.error);
}
