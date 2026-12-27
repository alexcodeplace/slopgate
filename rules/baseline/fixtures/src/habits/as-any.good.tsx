// This is as good as any other sentence, whatever: any word goes.
/* const value: any = payload as any; */
/** @type {Array<any>} */
export const sentence = "as good as any, and so on: any";
export const template = `Record<string, any> ${sentence} as any`;
export const any = 1;
export const holder = { any, company: "as any" };
export const read = holder.any;
export const values: Array<unknown> = [];
export type Anything = Record<string, unknown>;
export const expression = /: any as any/;
export const View = () => <p title="as any">as good as any: any don't {/* as any */}</p>;
