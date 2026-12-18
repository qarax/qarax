-- How the VMs made from a template boot its OCI image (see vms.image_boot),
-- unless the request to create one says. NULL leaves it to the request, and
-- OverlayBD when neither says.
ALTER TABLE vm_templates ADD COLUMN image_boot image_boot;
ALTER TABLE vm_templates ADD CONSTRAINT vm_templates_image_boot_with_image_ref
    CHECK (image_boot IS NULL OR image_ref IS NOT NULL);
