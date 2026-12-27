// in a real app this would send a message
// TODO: implement the second page
/* placeholder implementation */
export function pay(): never {
  throw new Error("not implemented");
}
export function refund(): never {
  throw new HttpError(501, `Refund is not implemented`);
}
export function charge() {
  return new Response("Not implemented", { status: 501 });
}
