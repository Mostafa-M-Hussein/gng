// NEGATIVE (god-object near-miss): a DTO/interface-like data holder with MANY
// fields but ZERO methods. No behavior, no coupling. Not a god object.

export class OrderRecordDto {
  id = 0;
  customerId = 0;
  status = "";
  currency = "";
  subtotal = 0;
  tax = 0;
  shipping = 0;
  discount = 0;
  total = 0;
  itemCount = 0;
  shippingName = "";
  shippingLine1 = "";
  shippingLine2 = "";
  shippingCity = "";
  shippingState = "";
  shippingPostal = "";
  shippingCountry = "";
  billingName = "";
  billingPostal = "";
  placedAt = 0;
  shippedAt = 0;
  deliveredAt = 0;
  notes = "";
}
