export const cast = source as any;
try { first(); } catch {}
source!.close();
console.log(cast);
