-- The user layer is trusted: it subscribes to the text-bearing point
-- without any grant and answers the fire.
kage.on('transform_context', function(data)
  kage.notify('user_seen')
  return data
end)
