// eval(code) and new Function(code) are only words here.
export const text = "eval(code); new Function(code)";
export const script = redis.eval("return 1", 0);
export const element = page.$eval("a", (link) => link.textContent);
export const evaluate = (value: number) => value;
export const kind = value instanceof Function;
