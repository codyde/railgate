import { RpcError } from "./rpc.js";

export const ERROR_METHOD_NOT_FOUND = -32601;
export const ERROR_INVALID_PARAMS = -32602;
export const ERROR_NOT_AUTHENTICATED = -32001;
export const ERROR_CAPABILITY_UNSUPPORTED = -32002;
export const ERROR_PROVIDER = -32000;

/** The user has no usable Railway credentials. */
export class NotAuthenticatedError extends RpcError {
  constructor(
    message = "Not logged in to Railway. Authenticate with the Railway plugin first."
  ) {
    super(ERROR_NOT_AUTHENTICATED, message);
    this.name = "NotAuthenticatedError";
  }
}

/** A Railway-side failure with a user-facing message. */
export class ProviderError extends RpcError {
  constructor(message: string, data?: unknown) {
    super(ERROR_PROVIDER, message, data);
    this.name = "ProviderError";
  }
}

export function invalidParams(message: string): RpcError {
  return new RpcError(ERROR_INVALID_PARAMS, `Invalid params: ${message}`);
}
