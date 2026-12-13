// SPDX-License-Identifier: AGPL-3.0-or-later

// Only the presentation data crosses IPC. Rust owns the original tool call,
// the opaque requestState, the schema used for validation, and the roots.
type Scalar = string | number | boolean;

interface Property {
  type: "string" | "number" | "integer" | "boolean";
  title?: string;
  description?: string;
  enum?: Scalar[];
  enumNames?: string[];
  minLength?: number;
  maxLength?: number;
  minimum?: number;
  maximum?: number;
  default?: Scalar;
}

export interface McpInputRequired {
  continuation_id: string;
  round_trip_count: number;
  requests_roots: boolean;
  forms: {
    id: string;
    message: string;
    requestedSchema: {
      type: "object";
      title?: string;
      description?: string;
      properties: Record<string, Property>;
      required?: string[];
    };
  }[];
}

type FormResponse =
  | { action: "accept"; content: Record<string, Scalar> }
  | { action: "decline" | "cancel" };

export type McpAction = FormResponse["action"];
export interface McpResponses {
  forms: Record<string, FormResponse>;
  share_roots: boolean;
}

interface Field extends Property {
  key: string;
  label: string;
  required: boolean;
  // Svelte binds cleared numeric inputs as null.
  value?: Scalar | null;
}

export interface McpForm {
  id: string;
  message: string;
  title?: string;
  description?: string;
  fields: Field[];
}

export const MCP_TEXT_LIMIT = 8192;

function checkKey(key: string) {
  if (!key.trim() || ["__proto__", "constructor", "prototype"].includes(key) || /\p{Cc}/u.test(key)) {
    throw new Error("Invalid MCP input name.");
  }
}

/** Editable copies for one round. Never carry answers into the next round. */
export function normalizeMcpForms(input: McpInputRequired): McpForm[] {
  let count = 0;
  return input.forms.map(({ id, message, requestedSchema }) => {
    checkKey(id);
    const fields = Object.entries(requestedSchema.properties).map(([key, property]) => {
      checkKey(key);
      if (++count > 16) throw new Error("Too many MCP input fields.");
      const required = requestedSchema.required?.includes(key) ?? false;
      const checkbox = property.type === "boolean" && !property.enum;
      return {
        ...property,
        key,
        label: property.title?.trim() || key,
        required,
        value: property.default ?? (checkbox && required ? false : undefined),
      };
    });
    return { id, message, title: requestedSchema.title, description: requestedSchema.description, fields };
  });
}

function validateField(field: Field) {
  const { label, value, type, required, enum: options } = field;
  if (value == null || (type === "string" && value === "")) {
    if (required) throw new Error(`Enter a value for ${label}.`);
    return undefined;
  }
  const valid = type === "integer" ? Number.isSafeInteger(value)
    : type === "number" ? Number.isFinite(value)
    : type === "boolean" ? typeof value === "boolean"
    : type === "string" && typeof value === "string" && value.length <= MCP_TEXT_LIMIT
      && !/\p{Cc}/u.test(value) && (!required || value.trim().length > 0);
  if (!valid || (options && !options.includes(value))) {
    throw new Error(`Choose a valid value for ${label}.`);
  }
  // Match native validation before submitting a one-shot continuation.
  if (typeof value === "string") {
    const length = Array.from(value).length;
    if (field.minLength !== undefined && length < field.minLength) {
      throw new Error(`Enter at least ${field.minLength} characters for ${label}.`);
    }
    if (field.maxLength !== undefined && length > field.maxLength) {
      throw new Error(`Enter at most ${field.maxLength} characters for ${label}.`);
    }
  } else if (typeof value === "number") {
    if (field.minimum !== undefined && value < field.minimum) throw new Error(`The minimum for ${label} is ${field.minimum}.`);
    if (field.maximum !== undefined && value > field.maximum) throw new Error(`The maximum for ${label} is ${field.maximum}.`);
  }
  return value;
}

/** Decline and Cancel never include draft answers or consent to share folders. */
export function buildMcpResponses(
  forms: McpForm[],
  requestsRoots: boolean,
  action: McpAction,
): McpResponses {
  const responses: Record<string, FormResponse> = {};
  for (const form of forms) {
    if (action !== "accept") {
      responses[form.id] = { action };
      continue;
    }
    const content: Record<string, Scalar> = {};
    for (const field of form.fields) {
      const value = validateField(field);
      if (value !== undefined) content[field.key] = value;
    }
    responses[form.id] = { action, content };
  }
  return { forms: responses, share_roots: requestsRoots && action === "accept" };
}
