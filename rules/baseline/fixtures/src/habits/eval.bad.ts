declare const code: string;
eval(code);
window.eval(code);
globalThis?.eval(code);
(0, eval)(code);
export const made = new Function("a", code);
export const called = Function(code)();
