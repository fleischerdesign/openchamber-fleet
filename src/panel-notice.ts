/** A Fleet service request failure, carrying the service's stable error code. */
export class PanelRequestError extends Error {
  readonly code?: string;

  constructor(message: string, code?: string) {
    super(message);
    this.name = 'PanelRequestError';
    this.code = code;
  }
}

export interface PanelNotice {
  readonly message: string;
  readonly tone: 'warning' | 'error' | 'info' | 'success';
}

const NO_PROJECT = 'No Fleet project yet. Run `fleet init` in the project, then reload.';

/**
 * The notice for a failed configuration-document load. A missing project is a normal first-run
 * state, not an error; every other failure keeps the generic error path.
 */
export function panelLoadNotice(error: unknown): PanelNotice | null {
  if (error instanceof PanelRequestError && error.code === 'config-missing') {
    return { message: NO_PROJECT, tone: 'warning' };
  }
  if (error instanceof Error && /not found/i.test(error.message)) {
    return { message: NO_PROJECT, tone: 'warning' };
  }
  return null;
}
