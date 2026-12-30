export class RequestContext { id: string = ""; constructor() {} }
export function a() { return new RequestContext(); }
export function b() { return new RequestContext(); }
export function c() { return new RequestContext(); }
