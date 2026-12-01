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

const NO_PROJECT =
  'No Fleet project yet. Run `fleet init` in the project, or save this form to create it here.';

/** The notice for an editor view with no project file yet; saving the form creates it. */
export function panelProjectNotice(configMissing: boolean | undefined): PanelNotice | null {
  return configMissing ? { message: NO_PROJECT, tone: 'warning' } : null;
}

/**
 * The notice for a failed configuration-document load. Only the explicit `config-missing` code
 * is treated as a first-run state; any other failure keeps the generic error path.
 */
export function panelLoadNotice(error: unknown): PanelNotice | null {
  if (error instanceof PanelRequestError && error.code === 'config-missing') {
    return { message: NO_PROJECT, tone: 'warning' };
  }
  return null;
}
