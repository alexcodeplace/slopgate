// @ts-ignore
export const one: number = "1";
// @ts-expect-error a reason does not change it
export const two: number = "2";
/* @ts-ignore */
export const three: number = "3";
//@ts-nocheck
export const View = () => <p>{/* @ts-ignore */}</p>;
