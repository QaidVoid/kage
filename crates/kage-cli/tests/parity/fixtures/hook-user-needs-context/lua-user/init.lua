-- The user layer is trusted: it subscribes to the user point without
-- any grant and answers the fire.
kage.on('user', function()
  kage.notify('user_seen')
end)
