-- Labels are called restrictions (ADR 0011). The rows and the bits stay as they are.

ALTER TABLE labels RENAME TO restrictions;
ALTER TABLE sources RENAME COLUMN label_mask TO restriction_mask;
ALTER TABLE items RENAME COLUMN label_mask TO restriction_mask;
