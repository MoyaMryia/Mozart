-- Disable PipeWire/WirePlumber management of Mozart dedicated USB audio cards
-- so SSH user sessions cannot override ALSA mixer gain when mozart.service stops.
table.insert(alsa_monitor.rules, {
  matches = {
    {
      { "device.name", "matches", "alsa_card.usb-CF-IC_HK_MIC*" },
    },
    {
      { "device.name", "matches", "alsa_card.usb-C-Media_Electronics_Inc._USB_PnP_Sound_Device*" },
    },
  },
  apply_properties = {
    ["device.disabled"] = true,
  },
})
