declare const source: unknown;
export const cast = source as any;
export const castList = source as any[];
export const checked = source satisfies any;
export let annotated: any = 1;
export function take(first: any, second?: any) { return [first, second]; }
export type Alias = any;
export type Keyed = { [key: string]: any };
export type Mapped<T> = { [K in keyof T as `get${string & K}`]: any };
export const map = new Map<string, any>();
export const rest = (...items: any[]) => items;
export function widened<T = any>(value: T) { return value; }
export const values: Array<any> = [];
export type Loader = () => Promise<any>;
export type Payload = Record<string, any>;
export const View = () => <p title={source as any}>text</p>;
